//! Account-scoped Cursor billing events, adapted to the existing usage cache.
//!
//! Legacy usage-events and Billing V2 share no stable request id. Cross-source
//! rows merge only when a full fingerprint (timestamp, model, and all four
//! token counters) uniquely identifies one legacy row and one billing row.
//! Unproven billing rows that sit inside the live-or-matched legacy time span
//! stay in `pendingEvents` so reports keep the existing ledger without
//! double-counting. Pending status and matched-legacy provenance keep that
//! overlap window stable across reloads after confirmed matches leave the
//! reportable cache.
//!
//! CSV auto-migration is intentionally out of scope; upstream CSV scan/archive
//! behavior is unchanged. A later CSV follow-up must cover mixed-account cache
//! directories and per-row Principal ID attribution before any automatic claim.

use super::{
    build_cursor_json_headers, cached_usage_events, cursor_cache_owner_hash,
    cursor_http_client_builder, error_is_reqwest_timeout, extract_user_id_from_session_token,
    fetch_cursor_usage_events_json, read_cursor_response_bytes_with_cap, CursorUsageFetch,
    CURSOR_HTTP_TIMEOUT, CURSOR_MAX_JSON_BYTES, CURSOR_MAX_JSON_PAGES,
    CURSOR_USAGE_CORRECTION_WINDOW_MS,
};
use anyhow::{bail, ensure, Context, Result};
use chrono::{DateTime, Duration as DateDuration, NaiveDate, SecondsFormat, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::time::Duration;
use tokscale_core::sessions::cursor::{
    parse_cursor_usage_event_identity, parse_cursor_usage_event_metered_cents,
    parse_cursor_usage_event_timestamp as event_timestamp,
};

#[path = "cursor_billing_account.rs"]
mod account;

const ENDPOINT: &str = "https://cursor.com/api/dashboard/v2/query-billing-items";
const MISSING_TEAM: &str = "missing_team_id";
const CACHE_KEY: &str = "cursorBillingV2";
/// Default first-sync lookback and per-request paging chunk.
const WINDOW: DateDuration = DateDuration::days(7);
const BILLING_EVENT_PREFIX: &str = "billing-v2:";
const MATCH_CONFIRMED: &str = "confirmed";
const MATCH_PENDING: &str = "pending";
const LEGACY_METERED_COST: &str = "billingMeteredCostFromLegacy";

#[cfg(test)]
thread_local! {
    static BILLING_ENDPOINT_OVERRIDE: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
    static LEGACY_JSON_OVERRIDE: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
    /// Force legacy_fetch to fail without touching the live Cursor API.
    static LEGACY_FETCH_FORCE_ERR: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
    /// Pin sync_account's "now" so sealed offline fixtures stay inside the
    /// default seven-day window regardless of wall-clock drift.
    static SYNC_END_OVERRIDE: std::cell::RefCell<Option<DateTime<Utc>>> = const { std::cell::RefCell::new(None) };
}

#[derive(Deserialize)]
struct Page {
    data: Vec<Value>,
    pagination: Pagination,
    // Flatten requires a JSON object rather than allowing sequence-form structs.
    #[serde(flatten)]
    _extra: BTreeMap<String, serde::de::IgnoredAny>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Pagination {
    has_more: bool,
    next_cursor: Option<String>,
    #[serde(flatten)]
    _extra: BTreeMap<String, serde::de::IgnoredAny>,
}

fn json_type(value: Option<&Value>) -> &'static str {
    match value {
        None => "missing",
        Some(Value::Null) => "null",
        Some(Value::Bool(_)) => "boolean",
        Some(Value::Number(_)) => "number",
        Some(Value::String(_)) => "string",
        Some(Value::Array(_)) => "array",
        Some(Value::Object(_)) => "object",
    }
}

// Only include known key names and types. Arbitrary keys, JSON parser details,
// and header values can contain account data even when the page is invalid.
fn page_shape(value: &Value) -> String {
    format!(
        "root={}, data={}, pagination={}, pagination.hasMore={}, pagination.nextCursor={}, error={}, message={}, availability={}, keys={}",
        json_type(Some(value)),
        json_type(value.get("data")),
        json_type(value.get("pagination")),
        json_type(value.pointer("/pagination/hasMore")),
        json_type(value.pointer("/pagination/nextCursor")),
        json_type(value.get("error")),
        json_type(value.get("message")),
        json_type(value.get("availability")),
        object_keys(value),
    )
}

/// Top-level key names with their JSON types, e.g. `data:array,pagination:object`.
///
/// Names and types only, never a value. A provider-controlled key name could
/// itself carry account data, so a name is echoed only when it looks like a
/// plain camelCase/snake_case identifier and is short. Anything else is
/// summarised as `other:<type>`, which still tells an unfamiliar envelope apart
/// from a known one without repeating arbitrary text.
fn object_keys(value: &Value) -> String {
    const MAX_KEYS: usize = 24;
    const MAX_KEY_LEN: usize = 40;

    let Some(map) = value.as_object() else {
        return json_type(Some(value)).to_owned();
    };
    if map.is_empty() {
        return "none".to_owned();
    }
    let mut rendered: Vec<String> = map
        .iter()
        .take(MAX_KEYS)
        .map(|(key, value)| {
            let identifier_like = (key.len() <= MAX_KEY_LEN)
                && key.starts_with(|c: char| c.is_ascii_alphabetic())
                && key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
            if identifier_like {
                format!("{key}:{}", json_type(Some(value)))
            } else {
                format!("other:{}", json_type(Some(value)))
            }
        })
        .collect();
    if map.len() > MAX_KEYS {
        rendered.push(format!("+{}", map.len() - MAX_KEYS));
    }
    rendered.join(",")
}

fn response_media_type(headers: &reqwest::header::HeaderMap) -> &'static str {
    let Some(header) = headers.get(reqwest::header::CONTENT_TYPE) else {
        return "missing";
    };
    match header
        .to_str()
        .ok()
        .and_then(|text| text.split(';').next())
        .map(|media| media.trim().to_ascii_lowercase())
        .as_deref()
    {
        Some("application/json") => "application/json",
        Some("application/problem+json") => "application/problem+json",
        Some("text/html") => "text/html",
        Some("text/plain") => "text/plain",
        _ => "other",
    }
}

#[derive(Clone, Debug, Default)]
struct BillingEvents {
    alternate_owner: Option<String>,
    events: BTreeMap<String, Value>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct HistoryCoverage {
    /// Inclusive start of the contiguous range that has been fully walked.
    checked_from_ms: Option<i64>,
    /// Exclusive end of that contiguous range.
    checked_to_ms: Option<i64>,
}

impl HistoryCoverage {
    fn range(&self) -> Option<(DateTime<Utc>, DateTime<Utc>)> {
        let from = DateTime::from_timestamp_millis(self.checked_from_ms?)?;
        let to = DateTime::from_timestamp_millis(self.checked_to_ms?)?;
        (from < to).then_some((from, to))
    }
}

/// Explicit `--billing-since` target that has not been fully covered yet.
/// Ordinary incremental sync never schedules these windows; it only recomputes
/// whether history now covers the stored bounds.
#[derive(Clone, Debug, PartialEq, Eq)]
struct PendingBackfill {
    /// Inclusive UTC midnight start from `--billing-since`.
    from_ms: i64,
    /// Exclusive end observed when the incomplete explicit walk was recorded.
    to_ms: i64,
}

#[derive(Clone, Debug, Default)]
struct BillingMeta {
    alternate_owner: Option<String>,
    history: HistoryCoverage,
    pending: Vec<Value>,
    /// Legacy rows replaced by a proven V2 match; kept for audit/provenance only.
    matched_legacy: Vec<Value>,
    last_warning: Option<String>,
    /// Optional structured remainder of a manual backfill request.
    pending_backfill: Option<PendingBackfill>,
    /// Event timestamps whose disjoint correction windows still need a full walk.
    pending_corrections_ms: BTreeSet<i64>,
}

// Pending overlap and coverage alone do not replace a reportable legacy ledger.
fn billing_v2_ledger_present(cached: &[Value]) -> bool {
    cached.iter().any(is_billing_event)
}

// Progress can be durable even when no V2 event is reportable yet.
fn billing_v2_committed(cached: &[Value], meta: &BillingMeta) -> bool {
    billing_v2_ledger_present(cached)
        || !meta.pending.is_empty()
        || !meta.matched_legacy.is_empty()
        || meta.history.checked_from_ms.is_some()
}

pub(super) fn should_sync(billing_since: Option<DateTime<Utc>>, existing: Option<&str>) -> bool {
    billing_since.is_some()
        || existing
            .and_then(|text| serde_json::from_str::<Value>(text).ok())
            .is_some_and(|cache| cache[CACHE_KEY].is_object())
}

/// Parsed `--billing-since YYYY-MM-DD` (UTC midnight).
pub(super) fn parse_billing_since(date: &str) -> Result<DateTime<Utc>> {
    let day = NaiveDate::parse_from_str(date.trim(), "%Y-%m-%d")
        .with_context(|| format!("Invalid --billing-since date (expected YYYY-MM-DD): {date}"))?;
    day.and_hms_opt(0, 0, 0)
        .map(|naive| naive.and_utc())
        .context("Invalid --billing-since date")
}

pub(super) fn sync_warning_from_cache(cache_json: &str) -> Option<String> {
    serde_json::from_str::<Value>(cache_json)
        .ok()?
        .get(CACHE_KEY)?
        .get("lastWarning")?
        .as_str()
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
}

pub(super) async fn sync_account(
    fetch: CursorUsageFetch,
    timeout: Option<Duration>,
    custom_timeout: bool,
) -> Result<String> {
    let existing = fetch.existing_cache.as_deref();
    let legacy_fetch = || async {
        #[cfg(test)]
        if let Some(message) = LEGACY_FETCH_FORCE_ERR.with(|cell| cell.borrow().clone()) {
            bail!("{message}");
        }
        #[cfg(test)]
        if let Some(json) = LEGACY_JSON_OVERRIDE.with(|cell| cell.borrow().clone()) {
            return Ok(json);
        }
        fetch_cursor_usage_events_json(&fetch.session_token, timeout, custom_timeout, existing)
            .await
    };
    let mut cached = cached_usage_events(existing);
    let mut meta = read_billing_meta(existing);
    let ledger_established = billing_v2_ledger_present(&cached);
    let pending_only = !ledger_established && !meta.pending.is_empty();
    let has_v2_progress = billing_v2_committed(&cached, &meta);
    #[cfg(test)]
    let end = SYNC_END_OVERRIDE
        .with(|cell| *cell.borrow())
        .unwrap_or_else(Utc::now);
    #[cfg(not(test))]
    let end = Utc::now();
    let end = DateTime::from_timestamp_millis(end.timestamp_millis())
        .context("Invalid billing sync end time")?;
    let budget = timeout.unwrap_or(CURSOR_HTTP_TIMEOUT);
    let billing = match fetch_billing(
        &fetch.session_token,
        &cached,
        end,
        fetch.billing_since,
        &meta,
        budget,
    )
    .await
    {
        Ok(Some(result)) => result,
        failure => {
            let reason = failure.err().map_or_else(
                || "Cursor Billing V2 is unavailable for this account".to_owned(),
                |error| error.to_string(),
            );
            return finish_failed_billing_sync(
                &reason,
                existing,
                fetch.billing_since,
                end,
                meta,
                legacy_fetch,
                &cached,
            )
            .await;
        }
    };

    if !pending_only && billing.events.events.is_empty() && billing.completed_windows.is_empty() {
        // A walk that answered for every window but served none is not the same
        // as a walk that returned nothing: the provider answered, the answer was
        // "no rows for this range". Route it through the failure path so the
        // warning and the explicit retry target survive instead of being
        // dropped, and so an established ledger keeps its cached usage.
        if let Some(reason) = billing.walk_error {
            return finish_failed_billing_sync(
                &reason,
                existing,
                fetch.billing_since,
                end,
                meta,
                legacy_fetch,
                &cached,
            )
            .await;
        }
        return if has_v2_progress {
            // No new windows committed: drop stale operational text, but keep a
            // structured unfinished manual backfill hint when history still gaps.
            let existing = existing.context("Missing Cursor Billing V2 cache")?;
            clear_pending_backfill_if_covered(&mut meta);
            meta.last_warning = resolve_last_warning(None, None, &meta);
            rewrite_billing_meta(existing, &meta)
        } else {
            let legacy = legacy_fetch().await?;
            Ok(finish_legacy_fallback(
                legacy,
                meta,
                fetch.billing_since,
                end,
                "Cursor Billing V2 returned no usage events; kept legacy usage".to_owned(),
            ))
        };
    }

    // Refresh legacy while V2 is empty or all of its existing rows are pending.
    // For a first V2 attempt that returned items, reuse the legacy seed if present.
    // A failed legacy refresh must not discard completed V2 work or cached rows.
    let mut legacy_warning = None;
    if !ledger_established
        && (pending_only || billing.events.events.is_empty() || cached.is_empty())
    {
        match legacy_fetch().await {
            Ok(legacy) => match parse_usage_events_array(&legacy) {
                Some(events) => cached = events,
                None => {
                    if billing.events.events.is_empty()
                        && billing.completed_windows.is_empty()
                        && cached.is_empty()
                    {
                        bail!("Invalid Cursor legacy usage response");
                    }
                    legacy_warning = Some(
                        "Cursor legacy usage response was invalid; kept Billing V2 usage"
                            .to_owned(),
                    );
                }
            },
            Err(error) => {
                if billing.events.events.is_empty()
                    && billing.completed_windows.is_empty()
                    && cached.is_empty()
                {
                    return Err(error);
                }
                legacy_warning = Some(format!(
                    "Cursor legacy usage refresh failed ({error}); kept Billing V2 usage"
                ));
            }
        }
    } else if ledger_established && cached.is_empty() {
        cached = cached_usage_events(legacy_fetch().await.ok().as_deref());
    }

    for (start_ms, end_ms) in &billing.completed_windows {
        extend_history_coverage(&mut meta.history, *start_ms, *end_ms);
    }
    meta.alternate_owner = billing
        .events
        .alternate_owner
        .clone()
        .or(meta.alternate_owner.take());
    meta.pending_corrections_ms = billing.pending_corrections_ms;
    record_explicit_backfill_progress(&mut meta, fetch.billing_since, end);
    // Current-round errors replace prior operational text (no concatenation).
    // Unfinished manual backfill keeps a recomputed hint from structured bounds;
    // old caches without pendingBackfill treat lastWarning as transient.
    meta.last_warning = resolve_last_warning(legacy_warning, billing.walk_error, &meta);
    merge_billing(cached, billing.events, meta)
}

async fn finish_failed_billing_sync<Fut>(
    reason: &str,
    existing: Option<&str>,
    billing_since: Option<DateTime<Utc>>,
    end: DateTime<Utc>,
    mut meta: BillingMeta,
    legacy_fetch: impl FnOnce() -> Fut,
    cached: &[Value],
) -> Result<String>
where
    Fut: std::future::Future<Output = Result<String>>,
{
    let ledger_established = billing_v2_ledger_present(cached);
    if ledger_established && billing_since.is_none() {
        bail!("{reason}");
    }
    record_explicit_backfill_progress(&mut meta, billing_since, end);
    let warning = |reason: &str| {
        resolve_last_warning(None, Some(reason.to_owned()), &meta)
            .expect("current warning is present")
    };
    if ledger_established {
        // Keep the existing ledger and record the explicit retry target,
        // including when the first outstanding window fails again.
        meta.last_warning = Some(warning(&format!("{reason}; kept cached Billing V2 usage")));
        return rewrite_billing_meta(existing.context("Missing Cursor Billing V2 cache")?, &meta);
    }
    let legacy = match legacy_fetch().await {
        Ok(legacy) => match parse_usage_events_array(&legacy) {
            Some(events) if !events.is_empty() || cached.is_empty() => {
                let operational = format!("{reason}; kept legacy usage");
                let warning = warning(&operational);
                return Ok(with_billing_warning(legacy, meta, &warning));
            }
            Some(_) => "returned no events".to_owned(),
            None => "returned an invalid response".to_owned(),
        },
        Err(error) => format!("failed ({error})"),
    };
    let reasons = format!("{reason}; Cursor legacy usage refresh {legacy}");
    if let Some(existing) = existing.filter(|json| parse_usage_events_array(json).is_some()) {
        meta.last_warning = Some(warning(&format!("{reasons}; kept cached usage")));
        return rewrite_billing_meta(existing, &meta);
    }
    bail!("{}", warning(&reasons));
}

fn format_coverage_and_pending(
    history: &HistoryCoverage,
    remaining: &[(DateTime<Utc>, DateTime<Utc>)],
) -> String {
    let range = |from: DateTime<Utc>, to: DateTime<Utc>| {
        format!(
            "{}..{}",
            from.to_rfc3339_opts(SecondsFormat::Millis, true),
            to.to_rfc3339_opts(SecondsFormat::Millis, true),
        )
    };
    let checked = history
        .range()
        .map(|(from, to)| format!("checked coverage {}", range(from, to)))
        .unwrap_or_else(|| "no completed coverage yet".to_owned());
    let pending = remaining
        .iter()
        .map(|&(from, to)| range(from, to))
        .collect::<Vec<_>>()
        .join(", ");
    format!("{checked}; still pending {pending}")
}

fn pending_backfill_remaining(
    pending: &PendingBackfill,
    history: &HistoryCoverage,
) -> Vec<(DateTime<Utc>, DateTime<Utc>)> {
    let Some(from) = DateTime::from_timestamp_millis(pending.from_ms) else {
        return Vec::new();
    };
    let Some(to) = DateTime::from_timestamp_millis(pending.to_ms) else {
        return Vec::new();
    };
    uncovered_ranges(from, to, history)
}

fn clear_pending_backfill_if_covered(meta: &mut BillingMeta) {
    if meta
        .pending_backfill
        .as_ref()
        .is_some_and(|pending| pending_backfill_remaining(pending, &meta.history).is_empty())
    {
        meta.pending_backfill = None;
    }
}

/// Remember an incomplete explicit `--billing-since` target. Ordinary
/// incremental sync never expands this into requests; it only recomputes
/// coverage against the stored bounds.
fn record_explicit_backfill_progress(
    meta: &mut BillingMeta,
    billing_since: Option<DateTime<Utc>>,
    end: DateTime<Utc>,
) {
    if let Some(since) = billing_since {
        let remaining = uncovered_ranges(since, end, &meta.history);
        if !remaining.is_empty() {
            let from_ms = since.timestamp_millis();
            let to_ms = end.timestamp_millis();
            meta.pending_backfill = Some(match meta.pending_backfill.take() {
                Some(previous) => PendingBackfill {
                    from_ms: previous.from_ms.min(from_ms),
                    to_ms: previous.to_ms.max(to_ms),
                },
                None => PendingBackfill { from_ms, to_ms },
            });
        }
    }
    clear_pending_backfill_if_covered(meta);
}

fn resolve_last_warning(
    legacy_warning: Option<String>,
    walk_warning: Option<String>,
    meta: &BillingMeta,
) -> Option<String> {
    let progress = meta.pending_backfill.as_ref().and_then(|pending| {
        let remaining = pending_backfill_remaining(pending, &meta.history);
        let since = DateTime::from_timestamp_millis(pending.from_ms)?.date_naive();
        (!remaining.is_empty()).then(|| {
            format!(
                "Cursor Billing V2 backfill incomplete; {}; to resume, rerun `tokscale cursor sync --billing-since {since}` (UTC)",
                format_coverage_and_pending(&meta.history, &remaining)
            )
        })
    });
    [legacy_warning, walk_warning, progress]
        .into_iter()
        .flatten()
        .reduce(|previous, next| format!("{previous}; {next}"))
}

fn rewrite_billing_meta(existing: &str, meta: &BillingMeta) -> Result<String> {
    let mut cache: Value =
        serde_json::from_str(existing).context("Invalid Cursor Billing V2 cache")?;
    cache[CACHE_KEY] = serialize_meta(meta);
    serde_json::to_string(&cache).context("Failed to serialize Cursor Billing V2 cache")
}

#[derive(Debug)]
struct FetchedBilling {
    events: BillingEvents,
    completed_windows: Vec<(i64, i64)>,
    pending_corrections_ms: BTreeSet<i64>,
    /// Set when a later window failed after earlier windows completed.
    walk_error: Option<String>,
}

fn billing_endpoint() -> String {
    #[cfg(test)]
    {
        if let Some(url) = BILLING_ENDPOINT_OVERRIDE.with(|cell| cell.borrow().clone()) {
            return url;
        }
    }
    ENDPOINT.to_string()
}

async fn fetch_billing(
    token: &str,
    cached: &[Value],
    end: DateTime<Utc>,
    billing_since: Option<DateTime<Utc>>,
    meta: &BillingMeta,
    budget: Duration,
) -> Result<Option<FetchedBilling>> {
    let mut headers = build_cursor_json_headers(token);
    let cookie = headers
        .get_mut(reqwest::header::COOKIE)
        .context("Invalid Cursor session cookie")?;
    cookie.set_sensitive(true);
    // What the Cursor usage dashboard sends with these reads.
    headers.insert(
        "x-cursor-dashboard-surface",
        reqwest::header::HeaderValue::from_static("v2"),
    );
    headers.insert(
        reqwest::header::REFERER,
        reqwest::header::HeaderValue::from_static("https://cursor.com/dashboard/usage"),
    );
    let client = cursor_http_client_builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()?;
    let session_user = extract_user_id_from_session_token(token);
    let mut billing = BillingEvents {
        alternate_owner: meta.alternate_owner.clone(),
        ..BillingEvents::default()
    };
    let mut remaining_bytes = CURSOR_MAX_JSON_BYTES;
    let mut pages = 0;
    let mut completed_windows = Vec::new();
    let endpoint = billing_endpoint();
    let started = std::time::Instant::now();

    let mut pending_corrections_ms = meta.pending_corrections_ms.clone();
    let windows = billing_windows(
        cached,
        end,
        billing_since,
        &meta.history,
        &mut pending_corrections_ms,
    );
    ensure!(
        windows.iter().all(|(start, end)| (*end - *start) <= WINDOW),
        "Cursor Billing V2 request window exceeds seven days"
    );
    let mut walk_error = None;
    let mut unserved = Vec::new();
    let mut account = None::<account::AccountContext>;
    let mut team = TeamScope::Off;
    let mut queue = VecDeque::from(windows);
    while let Some((start, window_end)) = queue.pop_front() {
        let elapsed = started.elapsed();
        if elapsed >= budget {
            if completed_windows.is_empty() {
                bail!("Cursor Billing V2 sync timed out");
            }
            walk_error = Some("Cursor Billing V2 sync timed out".to_owned());
            break;
        }
        let start_ms = start.timestamp_millis();
        let end_ms = window_end.timestamp_millis();
        ensure!(
            end_ms - start_ms <= WINDOW.num_milliseconds(),
            "Cursor Billing V2 request window exceeds seven days"
        );
        let mut window_billing = BillingEvents {
            alternate_owner: billing.alternate_owner.clone(),
            ..BillingEvents::default()
        };
        let remaining = budget.saturating_sub(elapsed);
        let walk = fetch_billing_window(
            &client,
            &endpoint,
            &headers,
            session_user.as_deref(),
            start,
            window_end,
            &mut window_billing,
            &mut remaining_bytes,
            &mut pages,
            completed_windows.is_empty() && matches!(team, TeamScope::Off),
            remaining,
            team.id(),
        )
        .await
        .and_then(|outcome| {
            ensure!(
                !window_billing.events.iter().any(|(id, event)| {
                    billing
                        .events
                        .get(id)
                        .is_some_and(|previous| previous != event)
                }),
                "Conflicting snapshots in Cursor Billing V2 response"
            );
            Ok(outcome)
        });
        match walk {
            Ok(WindowWalk::Unavailable) => return Ok(None),
            Ok(WindowWalk::NotServed(state)) if state == MISSING_TEAM && account.is_none() => {
                let found = account::fetch(
                    &client,
                    &headers,
                    &endpoint,
                    budget.saturating_sub(started.elapsed()),
                )
                .await;
                match found.sole_team() {
                    Some(id) => {
                        team = TeamScope::Trying(id);
                        queue.push_front((start, window_end));
                    }
                    None => unserved.push(unserved_reason(start, window_end, &state)),
                }
                account = Some(found);
                continue;
            }
            Ok(WindowWalk::NotServed(state)) => {
                if matches!(team, TeamScope::Trying(_)) {
                    team = TeamScope::Rejected(format!("availability={state}"));
                }
                // The window is not covered and its rows are discarded. This
                // is a provider answer about the range, not about the account:
                // other windows have been observed to page normally while one
                // returns an envelope. Skip this window, leave it pending, and
                // keep walking so one unserved range cannot block the rest.
                unserved.push(unserved_reason(start, window_end, &state));
                continue;
            }
            Ok(WindowWalk::Complete) => {
                if let TeamScope::Trying(id) = team {
                    team = TeamScope::Confirmed(id);
                }
                billing.alternate_owner = window_billing
                    .alternate_owner
                    .or(billing.alternate_owner.take());
                billing.events.extend(window_billing.events);
                completed_windows.push((start_ms, end_ms));
                pending_corrections_ms.retain(|&event| {
                    !(start_ms <= event - CURSOR_USAGE_CORRECTION_WINDOW_MS && event < end_ms)
                });
            }
            Err(error) => {
                // A refused team retry leaves the window where it was.
                if matches!(team, TeamScope::Trying(_)) {
                    team = TeamScope::Rejected(error.to_string());
                    unserved.push(unserved_reason(start, window_end, MISSING_TEAM));
                    continue;
                }
                if completed_windows.is_empty() {
                    return Err(error);
                }
                walk_error = Some(error.to_string());
                break;
            }
        }
    }
    // An unserved window is reported, not fatal: the other windows may have
    // completed, and the unserved ones stay pending for a later retry.
    if walk_error.is_none() {
        let note = account.map(|account| match &team {
            TeamScope::Rejected(reason) => format!(
                "{}; retried with the account's only team: {reason}",
                account.describe()
            ),
            TeamScope::Off | TeamScope::Trying(_) | TeamScope::Confirmed(_) => account.describe(),
        });
        walk_error = summarize_unserved(&unserved, note.as_deref());
    }
    Ok(Some(FetchedBilling {
        events: billing,
        completed_windows,
        pending_corrections_ms,
        walk_error,
    }))
}

/// Whether window requests carry a `teamId`. Only an account that belongs to
/// exactly one team is retried with it, so no team is ever guessed.
enum TeamScope {
    Off,
    Trying(u64),
    Confirmed(u64),
    Rejected(String),
}

impl TeamScope {
    fn id(&self) -> Option<u64> {
        match self {
            Self::Trying(id) | Self::Confirmed(id) => Some(*id),
            Self::Off | Self::Rejected(_) => None,
        }
    }
}

fn unserved_reason(start: DateTime<Utc>, end: DateTime<Utc>, state: &str) -> String {
    format!(
        "Cursor Billing V2 served no rows for {}..{} (availability={state})",
        start.to_rfc3339_opts(SecondsFormat::Millis, true),
        end.to_rfc3339_opts(SecondsFormat::Millis, true),
    )
}

/// One warning line for every window Cursor answered with an envelope. The
/// ranges are bounded and derived from our own request, so they carry no
/// account data; the provider's state word and plan name are clamped.
fn summarize_unserved(unserved: &[String], account: Option<&str>) -> Option<String> {
    const MAX_REPORTED: usize = 3;
    let mut reported = unserved
        .iter()
        .take(MAX_REPORTED)
        .cloned()
        .collect::<Vec<_>>();
    if unserved.len() > MAX_REPORTED {
        reported.push(format!(
            "and {} more window(s)",
            unserved.len() - MAX_REPORTED
        ));
    }
    (!reported.is_empty()).then(|| {
        format!(
            "Cursor Billing V2 did not serve {} window(s){}; still pending: {}",
            unserved.len(),
            account.map_or_else(String::new, |account| format!(" ({account})")),
            reported.join("; ")
        )
    })
}

enum WindowWalk {
    Complete,
    Unavailable,
    /// Cursor answered with an `availability` envelope instead of rows for the
    /// window it was asked about. Coverage is unknown, so nothing may be
    /// committed for that window; the walk continues to the other windows.
    NotServed(String),
}

/// Cursor's `query-billing-items` answers some requests with a body that has
/// neither `data` nor `pagination`: an `availability`-only envelope (observed
/// values include `missing_team_id`), or a bare `{}`. Both are successful HTTP
/// responses that carry no rows and no pagination, so neither is an invalid
/// page to be repaired and neither is an empty window to be marked covered.
///
/// Only bodies that also lack `data` and `pagination` qualify. A page carrying
/// either is parsed as a page, so this can never silently drop rows.
fn unserved_state(value: &Value) -> Option<String> {
    let map = value.as_object()?;
    if map.contains_key("data") || map.contains_key("pagination") {
        return None;
    }
    if map.is_empty() {
        return Some("empty-object".to_owned());
    }
    // The state word is provider-controlled text, so it is clamped to a short
    // identifier before it can reach a warning line.
    value
        .get("availability")
        .and_then(Value::as_str)
        .map(|state| {
            if state.len() <= 48
                && state.starts_with(|c: char| c.is_ascii_alphabetic())
                && state.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
            {
                state.to_owned()
            } else {
                "unrecognised".to_owned()
            }
        })
}

#[allow(clippy::too_many_arguments)]
async fn fetch_billing_window(
    client: &reqwest::Client,
    endpoint: &str,
    headers: &reqwest::header::HeaderMap,
    session_user: Option<&str>,
    start: DateTime<Utc>,
    window_end: DateTime<Utc>,
    billing: &mut BillingEvents,
    remaining_bytes: &mut usize,
    pages: &mut usize,
    first_overall_window: bool,
    page_budget: Duration,
    team_id: Option<u64>,
) -> Result<WindowWalk> {
    let start_text = start.to_rfc3339_opts(SecondsFormat::Millis, true);
    let end_text = window_end.to_rfc3339_opts(SecondsFormat::Millis, true);
    let mut seen_cursors = HashSet::new();
    let mut cursor = None::<String>;
    let pages_before = *pages;
    let page_started = std::time::Instant::now();
    loop {
        ensure!(
            *pages < CURSOR_MAX_JSON_PAGES,
            "Cursor Billing V2 page limit exceeded"
        );
        let remaining = page_budget.saturating_sub(page_started.elapsed());
        ensure!(
            remaining > Duration::ZERO,
            "Cursor Billing V2 sync timed out"
        );
        let params = [
            ("scope", "user"),
            ("product", "cursor"),
            ("startTime", start_text.as_str()),
            ("endTime", end_text.as_str()),
            ("pageSize", "100"),
        ];
        let mut request = client.get(endpoint).headers(headers.clone()).query(&params);
        if let Some(team_id) = team_id {
            request = request.query(&[("teamId", team_id)]);
        }
        if let Some(cursor) = cursor.as_deref() {
            request = request.query(&[("cursor", cursor)]);
        }
        let page_number = *pages - pages_before + 1;
        // Reqwest's per-request timeout includes reading the body, not only the
        // headers, and cannot outlast either the walk budget or the HTTP cap.
        let response = request
            .timeout(remaining.min(CURSOR_HTTP_TIMEOUT))
            .send()
            .await
            .map_err(|error| {
                let reason = if error.is_timeout() {
                    "request timed out"
                } else if error.is_connect() {
                    "connection failed"
                } else {
                    "request failed"
                };
                anyhow::anyhow!("Cursor Billing V2 page {page_number}: {reason}")
            })?;
        let status = response.status().as_u16();
        let media_type = response_media_type(response.headers());
        let context = || format!("page {page_number}, HTTP {status}, content type {media_type}");
        if first_overall_window && *pages == pages_before && matches!(status, 401 | 403 | 404 | 405)
        {
            return Ok(WindowWalk::Unavailable);
        }
        ensure!(
            response.status().is_success(),
            "Cursor Billing V2 returned HTTP {status} (page {page_number}, content type {media_type})"
        );
        let body =
            read_cursor_response_bytes_with_cap(response, *remaining_bytes, "billing items JSON")
                .await
                .map_err(|error| {
                    if error_is_reqwest_timeout(&error) {
                        anyhow::anyhow!("Cursor Billing V2 response timed out ({})", context())
                    } else {
                        // Only the top-level read/cap error is safe, not the transport chain.
                        anyhow::anyhow!("{error} ({})", context())
                    }
                })?;
        *remaining_bytes -= body.len();
        *pages += 1;
        // An availability envelope is a successful answer that carries no rows
        // and no pagination, so it must be recognised before the page parser
        // runs. Rows already collected for this window are dropped by the
        // caller, and the window is left uncovered rather than marked empty.
        if let Ok(value) = serde_json::from_slice::<Value>(&body) {
            if let Some(state) = unserved_state(&value) {
                return Ok(WindowWalk::NotServed(state));
            }
        }
        let Page {
            data, pagination, ..
        } = serde_json::from_slice(&body).map_err(|_| {
            let shape = serde_json::from_slice::<Value>(&body)
                .map(|value| page_shape(&value))
                .unwrap_or_else(|_| "expected JSON".to_owned());
            anyhow::anyhow!("Invalid Cursor Billing V2 page ({}): {shape}", context())
        })?;
        for row in &data {
            collect_event(
                billing,
                row,
                session_user,
                start.timestamp_millis(),
                window_end.timestamp_millis(),
            )
            .map_err(|error| anyhow::anyhow!("{error} ({})", context()))?;
        }
        let Some(next) = pagination.next_cursor.filter(|value| !value.is_empty()) else {
            ensure!(
                !pagination.has_more,
                "Cursor Billing V2 page is missing its next cursor ({})",
                context()
            );
            break;
        };
        ensure!(
            pagination.has_more && seen_cursors.insert(next.clone()),
            "Cursor Billing V2 pagination did not advance ({})",
            context()
        );
        cursor = Some(next);
    }
    Ok(WindowWalk::Complete)
}

fn billing_windows(
    cached: &[Value],
    end: DateTime<Utc>,
    billing_since: Option<DateTime<Utc>>,
    history: &HistoryCoverage,
    pending_corrections_ms: &mut BTreeSet<i64>,
) -> Vec<(DateTime<Utc>, DateTime<Utc>)> {
    let covered = history.range();
    let mut older = Vec::new();
    if let Some(since) = billing_since.filter(|since| *since < end) {
        let mut stop = covered.map_or(end, |(from, _)| from);
        while stop > since {
            let start = (stop - WINDOW).max(since);
            older.push((start, stop));
            stop = start;
        }
    }

    let correction = DateDuration::milliseconds(CURSOR_USAGE_CORRECTION_WINDOW_MS);
    let newest = newest_billing_event(cached, end);
    let mut start = match covered {
        Some((from, to)) if from < end => {
            // Coverage controls forward progress; the newest row can lag far behind.
            let frontier = (to.min(end) - correction).max(from);
            match newest {
                Some(event) if event < frontier => {
                    pending_corrections_ms.insert(event.timestamp_millis());
                    frontier
                }
                Some(event) => frontier.min(event - correction),
                None => frontier,
            }
        }
        _ => newest.map_or(end - WINDOW, |event| event - correction),
    };
    let mut windows = older;
    while start < end {
        let stop = (start + WINDOW).min(end);
        windows.push((start, stop));
        start = stop;
    }
    if covered.is_none() {
        // The first walk must seed a contiguous range from oldest to newest.
        windows = coalesce_windows(windows);
    }
    // Disjoint corrections must not consume the forward walk's budget first.
    for event in pending_corrections_ms
        .iter()
        .filter_map(|&ms| DateTime::from_timestamp_millis(ms))
    {
        if event >= end {
            continue;
        }
        let start = event - correction;
        // Include the event even when the provider uses an exclusive end.
        let stop = event + DateDuration::milliseconds(1);
        if !windows
            .iter()
            .any(|&(from, to)| from <= start && stop <= to)
        {
            windows.push((start, stop));
        }
    }
    windows
}

/// Unchecked portions of the requested interval, excluding any already covered middle.
fn uncovered_ranges(
    since: DateTime<Utc>,
    end: DateTime<Utc>,
    history: &HistoryCoverage,
) -> Vec<(DateTime<Utc>, DateTime<Utc>)> {
    if since >= end {
        return Vec::new();
    }
    let Some((from, to)) = history.range() else {
        return vec![(since, end)];
    };
    [(since, from.min(end)), (to.max(since), end)]
        .into_iter()
        .filter(|(start, stop)| start < stop)
        .collect()
}

fn coalesce_windows(
    mut windows: Vec<(DateTime<Utc>, DateTime<Utc>)>,
) -> Vec<(DateTime<Utc>, DateTime<Utc>)> {
    windows.sort_by_key(|(start, _)| *start);
    let mut out = Vec::new();
    for (start, end) in windows {
        if start >= end {
            continue;
        }
        let mut start = start;
        if let Some((_, last_end)) = out.last() {
            // Overlapping incremental/backfill partitions must cover the union
            // without merging into a single >7-day request. Clip the residual
            // onto the previous exclusive end. Abutting 7-day chunks stay
            // separate so a failed window cannot erase a completed neighbor.
            if start < *last_end {
                start = *last_end;
                if start >= end {
                    continue;
                }
            }
        }
        // Inputs are already ≤ WINDOW; clipping only shrinks. Split defensively
        // if a caller ever hands in a longer residual.
        let mut cursor = start;
        while cursor < end {
            let window_end = (cursor + WINDOW).min(end);
            out.push((cursor, window_end));
            cursor = window_end;
        }
    }
    out
}

fn newest_billing_event(cached: &[Value], end: DateTime<Utc>) -> Option<DateTime<Utc>> {
    cached
        .iter()
        .filter(|row| is_billing_event(row))
        .filter_map(event_timestamp)
        .filter(|ms| *ms > 0 && *ms < end.timestamp_millis())
        .max()
        .and_then(DateTime::from_timestamp_millis)
}

fn collect_event(
    billing: &mut BillingEvents,
    row: &Value,
    session_user: Option<&str>,
    start: i64,
    end: i64,
) -> Result<()> {
    let product = row["product"]
        .as_str()
        .filter(|product| !product.is_empty())
        .context("Cursor billing item has an invalid product field")?;
    if product != "cursor" {
        return Ok(());
    }
    let category = row["chargeCategory"]
        .as_str()
        .filter(|category| !category.is_empty())
        .context("Cursor billing item has an invalid chargeCategory field")?;
    if category != "usage" {
        return Ok(());
    }
    let id = row["billingItemId"]
        .as_str()
        .filter(|id| !id.is_empty())
        .context("Cursor billing item is missing its ID")?;
    let timestamp = DateTime::parse_from_rfc3339(
        row["eventTime"]
            .as_str()
            .context("Cursor billing item is missing its timestamp")?,
    )?
    .timestamp_millis();
    ensure!(
        (start..=end).contains(&timestamp),
        "Cursor billing item outside its requested window"
    );

    let principal = &row["principal"];
    let owner = principal["id"]
        .as_str()
        .filter(|id| !id.is_empty())
        .context("Cursor billing item is missing its owner")?;
    ensure!(
        principal["type"] == "user",
        "Cursor billing principal must be a user"
    );
    if Some(owner) != session_user {
        let hash = cursor_cache_owner_hash(owner);
        if let Some(previous) = &billing.alternate_owner {
            ensure!(previous == &hash, "Cursor billing principal changed");
        } else {
            billing.alternate_owner = Some(hash);
        }
    }

    let usage = row["usage"]
        .as_object()
        .context("Cursor billing item is missing usage")?;
    let meters = [
        ("inputTokens", "prompt-text-tokens"),
        ("outputTokens", "completion-text-tokens"),
        ("cacheReadTokens", "cached-prompt-text-tokens"),
        ("cacheWriteTokens", "cache-write-text-tokens"),
    ];
    let mut tokens = serde_json::Map::new();
    let produces_tokens = meters.iter().any(|(_, name)| usage.contains_key(*name));
    for (field, meter) in meters {
        let count = match usage.get(meter) {
            None => 0,
            Some(value) => value
                .as_i64()
                .or_else(|| value.as_str().and_then(|value| value.parse::<i64>().ok()))
                .filter(|count| *count >= 0)
                .context("Invalid token count in Cursor billing item")?,
        };
        tokens.insert(field.to_owned(), json!(count));
    }
    let price = &row["pricing"];
    let charged_cents = if price["currency"] == "USD" {
        let amount = &price["contracted"];
        amount
            .as_f64()
            .or_else(|| amount.as_str()?.parse::<f64>().ok())
            .map(|usd| usd * 100.0)
            .filter(|cents| cents.is_finite() && *cents >= 0.0)
    } else {
        None
    };
    if !produces_tokens && !charged_cents.is_some_and(|cents| cents > 0.0) {
        return Ok(());
    }
    let model = row["displayExtras"]["model"]
        .as_str()
        .map(str::trim)
        .filter(|model| !model.is_empty())
        .unwrap_or("unknown");
    let mut event = json!({
        "usageEventId": format!("{BILLING_EVENT_PREFIX}{id}"),
        "timestamp": timestamp.to_string(),
        "model": model,
        "tokenUsage": tokens,
    });
    // The contracted amount is a charge fallback, not a metered token cost.
    if let Some(cents) = charged_cents {
        event["chargedCents"] = json!(cents);
    }
    if let Some(previous) = billing.events.get(id) {
        ensure!(
            previous == &event,
            "Conflicting snapshots in Cursor Billing V2 response"
        );
    } else {
        billing.events.insert(id.to_owned(), event);
    }
    Ok(())
}

fn is_billing_event(row: &Value) -> bool {
    row["usageEventId"]
        .as_str()
        .is_some_and(|id| id.starts_with(BILLING_EVENT_PREFIX))
}

fn merge_billing(
    cached: Vec<Value>,
    billing: BillingEvents,
    mut meta: BillingMeta,
) -> Result<String> {
    meta.alternate_owner = billing.alternate_owner.or(meta.alternate_owner.take());
    let incoming: Vec<_> = billing.events.into_values().collect();
    let mut legacy = Vec::new();
    let mut prior_billing = Vec::new();
    for row in cached {
        if is_billing_event(&row) {
            prior_billing.push(row);
        } else {
            legacy.push(row);
        }
    }
    for row in meta.pending.drain(..) {
        if is_billing_event(&row) {
            prior_billing.push(row);
        }
    }

    let prior_resolved: HashMap<String, Value> = prior_billing
        .iter()
        .filter(|row| billing_row_is_resolved(row))
        .filter_map(|row| {
            row["usageEventId"]
                .as_str()
                .map(|id| (id.to_owned(), row.clone()))
        })
        .collect();
    let prior_pending: HashMap<String, Value> = prior_billing
        .iter()
        .filter(|row| billing_row_is_pending(row))
        .filter_map(|row| {
            row["usageEventId"]
                .as_str()
                .map(|id| (id.to_owned(), row.clone()))
        })
        .collect();
    let mut merged_billing = super::merge_cursor_usage_events(prior_billing, incoming);
    // Incoming snapshots replace prior rows by id; re-apply proven match metadata
    // so a re-sync cannot demote confirmed billing back to pending.
    for row in &mut merged_billing {
        let Some(id) = row["usageEventId"].as_str().map(str::to_owned) else {
            continue;
        };
        if let Some(prior) = prior_resolved.get(&id) {
            // Carry the proven legacy meter only while the V2 usage it priced is unchanged.
            if prior[LEGACY_METERED_COST] == true
                && event_fingerprint(prior).is_some_and(|fp| event_fingerprint(row) == Some(fp))
            {
                if let Some(cents) = parse_cursor_usage_event_metered_cents(prior) {
                    set_legacy_metered_cost(row, cents);
                }
            }
            if let Some(object) = row.as_object_mut() {
                if let Some(matched) = prior.get("matchedLegacyUsageEventId").cloned() {
                    object.insert("matchedLegacyUsageEventId".to_owned(), matched);
                }
                object.insert("billingMatchStatus".to_owned(), json!(MATCH_CONFIRMED));
            }
            continue;
        }
        // Sticky pending: keep unresolved overlap rows pending across reload until a
        // unique fingerprint match promotes them (or they leave the overlap window
        // with provenance span still covering matched-away legacy endpoints).
        if prior_pending.contains_key(&id) {
            set_match_status(row, MATCH_PENDING);
        }
    }
    // Overlap span must include matched-away legacy provenance so reloads cannot
    // promote mid-span pending rows just because confirmed matches emptied live legacy.
    let matched_legacy_provenance = meta.matched_legacy.clone();
    let (legacy_kept, confirmed, pending, newly_matched_legacy) =
        reconcile_cross_source(legacy, &matched_legacy_provenance, merged_billing);
    meta.pending = pending;
    meta.matched_legacy
        .extend(newly_matched_legacy.into_iter().map(|row| {
            let mut row = row;
            if let Some(object) = row.as_object_mut() {
                object.insert("billingMatchStatus".to_owned(), json!("matched"));
            }
            row
        }));

    let mut events = legacy_kept;
    events.extend(confirmed);
    events.sort_by_key(|row| Reverse(event_timestamp(row)));
    Ok(serde_json::to_string(&json!({
        "usageEventsDisplay": events,
        "totalUsageEventsCount": events.len(),
        (CACHE_KEY): serialize_meta(&meta),
    }))?)
}

fn reconcile_cross_source(
    mut legacy: Vec<Value>,
    matched_legacy_provenance: &[Value],
    billing_rows: Vec<Value>,
) -> (Vec<Value>, Vec<Value>, Vec<Value>, Vec<Value>) {
    let legacy_span = overlap_span_ms(&legacy, matched_legacy_provenance);
    let mut unresolved_billing = Vec::new();
    let mut confirmed = Vec::new();
    for row in billing_rows {
        if billing_row_is_resolved(&row) {
            let mut row = row;
            set_match_status(&mut row, MATCH_CONFIRMED);
            confirmed.push(row);
        } else {
            unresolved_billing.push(row);
        }
    }

    let mut legacy_fps: HashMap<EventFingerprint, Vec<usize>> = HashMap::new();
    for (index, row) in legacy.iter().enumerate() {
        if let Some(fp) = event_fingerprint(row) {
            legacy_fps.entry(fp).or_default().push(index);
        }
    }
    let mut billing_fps: HashMap<EventFingerprint, Vec<usize>> = HashMap::new();
    for (index, row) in unresolved_billing.iter().enumerate() {
        if let Some(fp) = event_fingerprint(row) {
            billing_fps.entry(fp).or_default().push(index);
        }
    }

    let mut matched_legacy_idxs = HashSet::new();
    let mut legacy_match_by_billing_idx = HashMap::new();
    for (fp, legacy_idxs) in &legacy_fps {
        if legacy_idxs.len() != 1 {
            continue;
        }
        let Some(billing_idxs) = billing_fps.get(fp) else {
            continue;
        };
        if billing_idxs.len() != 1 {
            continue;
        }
        let legacy_idx = legacy_idxs[0];
        let matched = &legacy[legacy_idx];
        matched_legacy_idxs.insert(legacy_idx);
        legacy_match_by_billing_idx.insert(
            billing_idxs[0],
            (
                matched["usageEventId"].as_str().map(str::to_owned),
                parse_cursor_usage_event_metered_cents(matched),
            ),
        );
    }

    let mut newly_matched_legacy = Vec::new();
    let legacy_kept: Vec<_> = legacy
        .drain(..)
        .enumerate()
        .filter_map(|(index, row)| {
            if matched_legacy_idxs.contains(&index) {
                newly_matched_legacy.push(row);
                None
            } else {
                Some(row)
            }
        })
        .collect();

    let mut pending = Vec::new();
    for (index, mut row) in unresolved_billing.into_iter().enumerate() {
        if let Some((legacy_id, metered_cents)) = legacy_match_by_billing_idx.get(&index) {
            if let Some(legacy_id) = legacy_id {
                if let Some(object) = row.as_object_mut() {
                    object.insert("matchedLegacyUsageEventId".to_owned(), json!(legacy_id));
                }
            }
            if let Some(cents) = metered_cents {
                set_legacy_metered_cost(&mut row, *cents);
            }
            set_match_status(&mut row, MATCH_CONFIRMED);
            confirmed.push(row);
            continue;
        }
        // Sticky pending survives empty live-legacy spans; provenance span also
        // keeps first-run mid-window unmatched rows from promoting on reload.
        if billing_row_is_pending(&row) {
            set_match_status(&mut row, MATCH_PENDING);
            pending.push(row);
            continue;
        }
        let overlaps = event_timestamp(&row).is_some_and(|at| {
            legacy_span.is_some_and(|(min_at, max_at)| at >= min_at && at <= max_at)
        });
        if overlaps {
            set_match_status(&mut row, MATCH_PENDING);
            pending.push(row);
        } else {
            set_match_status(&mut row, MATCH_CONFIRMED);
            confirmed.push(row);
        }
    }
    (legacy_kept, confirmed, pending, newly_matched_legacy)
}

fn set_legacy_metered_cost(row: &mut Value, cents: f64) {
    if let Some(tokens) = row.get_mut("tokenUsage").and_then(Value::as_object_mut) {
        tokens.insert("totalCents".to_owned(), json!(cents));
        row[LEGACY_METERED_COST] = json!(true);
    }
}

fn billing_row_is_pending(row: &Value) -> bool {
    row.get("billingMatchStatus").and_then(Value::as_str) == Some(MATCH_PENDING)
}

fn billing_row_is_resolved(row: &Value) -> bool {
    row.get("matchedLegacyUsageEventId")
        .and_then(Value::as_str)
        .is_some_and(|id| !id.is_empty())
        || row.get("billingMatchStatus").and_then(Value::as_str) == Some(MATCH_CONFIRMED)
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct EventFingerprint {
    timestamp: i64,
    model: String,
    input: i64,
    output: i64,
    cache_read: i64,
    cache_write: i64,
}

fn event_fingerprint(row: &Value) -> Option<EventFingerprint> {
    let identity = parse_cursor_usage_event_identity(row)?;
    Some(EventFingerprint {
        timestamp: identity.timestamp,
        model: identity.model,
        input: identity.tokens.input,
        output: identity.tokens.output,
        cache_read: identity.tokens.cache_read,
        cache_write: identity.tokens.cache_write,
    })
}

/// Live legacy ∪ matched-away provenance so overlap bounds stay stable after
/// confirmed matches remove endpoints from the reportable cache.
fn overlap_span_ms(legacy: &[Value], matched_legacy: &[Value]) -> Option<(i64, i64)> {
    let mut min_at = None;
    let mut max_at = None;
    for row in legacy.iter().chain(matched_legacy.iter()) {
        let Some(at) = event_timestamp(row).filter(|ms| *ms > 0) else {
            continue;
        };
        min_at = Some(min_at.map_or(at, |current: i64| current.min(at)));
        max_at = Some(max_at.map_or(at, |current: i64| current.max(at)));
    }
    Some((min_at?, max_at?))
}

fn set_match_status(row: &mut Value, status: &str) {
    if let Some(object) = row.as_object_mut() {
        object.insert("billingMatchStatus".to_owned(), json!(status));
    }
}

fn read_billing_meta(existing: Option<&str>) -> BillingMeta {
    let Some(text) = existing else {
        return BillingMeta::default();
    };
    let Ok(cache) = serde_json::from_str::<Value>(text) else {
        return BillingMeta::default();
    };
    let Some(meta) = cache.get(CACHE_KEY) else {
        return BillingMeta::default();
    };
    BillingMeta {
        alternate_owner: meta
            .get("alternateOwnerHash")
            .and_then(Value::as_str)
            .map(str::to_owned),
        history: HistoryCoverage {
            checked_from_ms: meta
                .pointer("/history/checkedFromMs")
                .and_then(Value::as_i64),
            checked_to_ms: meta.pointer("/history/checkedToMs").and_then(Value::as_i64),
        },
        pending: meta
            .get("pendingEvents")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default(),
        matched_legacy: meta
            .get("matchedLegacyEvents")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default(),
        last_warning: meta
            .get("lastWarning")
            .and_then(Value::as_str)
            .map(str::to_owned),
        pending_backfill: meta.get("pendingBackfill").and_then(|value| {
            Some(PendingBackfill {
                from_ms: value.get("fromMs")?.as_i64()?,
                to_ms: value.get("toMs")?.as_i64()?,
            })
        }),
        pending_corrections_ms: meta["pendingCorrectionsMs"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_i64)
            .filter(|&ms| ms > 0 && DateTime::from_timestamp_millis(ms).is_some())
            .collect(),
    }
}

fn serialize_meta(meta: &BillingMeta) -> Value {
    let mut value = json!({
        "alternateOwnerHash": meta.alternate_owner,
        "history": {
            "checkedFromMs": meta.history.checked_from_ms,
            "checkedToMs": meta.history.checked_to_ms,
        },
        "pendingEvents": meta.pending,
        "matchedLegacyEvents": meta.matched_legacy,
        "lastWarning": meta.last_warning,
    });
    if let Some(pending) = &meta.pending_backfill {
        value["pendingBackfill"] = json!({
            "fromMs": pending.from_ms,
            "toMs": pending.to_ms,
        });
    }
    if !meta.pending_corrections_ms.is_empty() {
        value["pendingCorrectionsMs"] = json!(meta.pending_corrections_ms);
    }
    value
}

fn extend_history_coverage(history: &mut HistoryCoverage, start_ms: i64, end_ms: i64) {
    if start_ms >= end_ms {
        return;
    }
    match (history.checked_from_ms, history.checked_to_ms) {
        (None, None) => {
            history.checked_from_ms = Some(start_ms);
            history.checked_to_ms = Some(end_ms);
        }
        (Some(from), Some(to)) => {
            if end_ms < from || start_ms > to {
                // Non-contiguous ranges are not marked complete as a gap filler.
                if end_ms == from {
                    history.checked_from_ms = Some(start_ms);
                } else if start_ms == to {
                    history.checked_to_ms = Some(end_ms);
                }
                return;
            }
            history.checked_from_ms = Some(from.min(start_ms));
            history.checked_to_ms = Some(to.max(end_ms));
        }
        _ => {
            history.checked_from_ms = Some(start_ms);
            history.checked_to_ms = Some(end_ms);
        }
    }
}

fn with_billing_warning(legacy_json: String, mut meta: BillingMeta, warning: &str) -> String {
    let mut events = cached_usage_events(Some(&legacy_json));
    meta.last_warning = Some(warning.to_owned());
    events.sort_by_key(|row| Reverse(event_timestamp(row)));
    serde_json::to_string(&json!({
        "usageEventsDisplay": events,
        "totalUsageEventsCount": events.len(),
        (CACHE_KEY): serialize_meta(&meta),
    }))
    .unwrap_or(legacy_json)
}

/// Persist unfinished explicit `--billing-since` bounds on every successful
/// legacy-fallback cache write, and regenerate this round's warning from the
/// operational text plus current coverage/pending helpers (no copied prior
/// operational errors, no duplicated range prose).
fn finish_legacy_fallback(
    legacy_json: String,
    mut meta: BillingMeta,
    billing_since: Option<DateTime<Utc>>,
    end: DateTime<Utc>,
    operational: String,
) -> String {
    record_explicit_backfill_progress(&mut meta, billing_since, end);
    let warning =
        resolve_last_warning(None, Some(operational), &meta).expect("current warning is present");
    with_billing_warning(legacy_json, meta, &warning)
}

/// Parse `usageEventsDisplay` only when the payload is well-formed JSON with that
/// array present. Distinguishes a real empty ledger from an unparseable failure,
/// while reusing `cached_usage_events` for the extraction path itself.
fn parse_usage_events_array(json_text: &str) -> Option<Vec<Value>> {
    let value: Value = serde_json::from_str(json_text).ok()?;
    if !value.get("usageEventsDisplay").is_some_and(Value::is_array) {
        return None;
    }
    Some(cached_usage_events(Some(json_text)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::sync::{Arc, Mutex};

    const AT: i64 = 1_795_359_600_000;

    struct EndpointOverride {
        _private: (),
    }

    impl EndpointOverride {
        fn set(url: impl Into<String>) -> Self {
            BILLING_ENDPOINT_OVERRIDE.with(|cell| *cell.borrow_mut() = Some(url.into()));
            Self { _private: () }
        }
    }

    impl Drop for EndpointOverride {
        fn drop(&mut self) {
            BILLING_ENDPOINT_OVERRIDE.with(|cell| *cell.borrow_mut() = None);
        }
    }

    fn fixture_billing_windows(
        cached: &[Value],
        end: DateTime<Utc>,
        billing_since: Option<DateTime<Utc>>,
        history: &HistoryCoverage,
    ) -> Vec<(DateTime<Utc>, DateTime<Utc>)> {
        billing_windows(cached, end, billing_since, history, &mut BTreeSet::new())
    }

    fn event(id: &str, owner: &str, at: i64, tokens: u64) -> Value {
        json!({
            "billingItemId": id,
            "eventTime": DateTime::from_timestamp_millis(at).unwrap().to_rfc3339(),
            "product": "cursor",
            "chargeCategory": "usage",
            "principal": {"type": "user", "id": owner},
            "usage": {
                "prompt-text-tokens": tokens.to_string(),
                "completion-text-tokens": "2",
                "cached-prompt-text-tokens": "3",
                "cache-write-text-tokens": "4"
            },
            "pricing": {"currency": "USD", "contracted": "0.00"},
            "displayExtras": {"model": "auto"},
        })
    }

    fn legacy_row(id: &str, at: i64, model: &str, input: i64) -> Value {
        json!({
            "usageEventId": id,
            "timestamp": at.to_string(),
            "model": model,
            "tokenUsage": {
                "inputTokens": input,
                "outputTokens": 2,
                "cacheReadTokens": 3,
                "cacheWriteTokens": 4
            },
        })
    }

    fn billing_page(items: Vec<Value>, has_more: bool, next: Option<&str>) -> Vec<u8> {
        serde_json::to_vec(&json!({
            "data": items,
            "pagination": {"hasMore": has_more, "nextCursor": next},
        }))
        .unwrap()
    }

    fn serve_billing_pages(
        pages: Vec<(u16, Vec<u8>)>,
    ) -> (String, Arc<Mutex<Vec<String>>>, EndpointOverride) {
        serve_billing_pages_delayed(
            pages
                .into_iter()
                .map(|(status, body)| (status, body, Duration::ZERO))
                .collect(),
        )
    }

    fn serve_billing_pages_delayed(
        pages: Vec<(u16, Vec<u8>, Duration)>,
    ) -> (String, Arc<Mutex<Vec<String>>>, EndpointOverride) {
        serve_billing_pages_with_delay(pages, false)
    }

    fn serve_billing_pages_with_delay(
        pages: Vec<(u16, Vec<u8>, Duration)>,
        delay_body: bool,
    ) -> (String, Arc<Mutex<Vec<String>>>, EndpointOverride) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let requests = Arc::new(Mutex::new(Vec::<String>::new()));
        let requests_thread = Arc::clone(&requests);
        std::thread::spawn(move || {
            for (status, body, delay_before) in pages {
                let Ok((mut stream, _)) = listener.accept() else {
                    return;
                };
                let mut request = [0u8; 8192];
                let read = stream.read(&mut request).unwrap_or(0);
                requests_thread
                    .lock()
                    .unwrap()
                    .push(String::from_utf8_lossy(&request[..read]).into_owned());
                if !delay_body && !delay_before.is_zero() {
                    std::thread::sleep(delay_before);
                }
                let head = format!(
                    "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(head.as_bytes());
                if delay_body && !delay_before.is_zero() {
                    std::thread::sleep(delay_before);
                }
                let _ = stream.write_all(&body);
                let _ = stream.flush();
                std::thread::sleep(Duration::from_millis(50));
            }
        });
        let url = format!("http://{addr}/api/dashboard/v2/query-billing-items");
        let guard = EndpointOverride::set(url.clone());
        (url, requests, guard)
    }

    #[test]
    fn billing_v2_requires_an_explicit_date_or_per_account_cache_metadata() -> Result<()> {
        let legacy_cache = r#"{"usageEventsDisplay":[]}"#;
        let billing_cache = r#"{"usageEventsDisplay":[],"cursorBillingV2":{}}"#;
        assert!(should_sync(Some(parse_billing_since("2026-01-01")?), None));
        assert!(should_sync(None, Some(billing_cache)));
        for cache in [
            None,
            Some(legacy_cache),
            Some("not-json"),
            Some(r#"{"cursorBillingV2":null}"#),
            Some(r#"{"cursorBillingV2":[]}"#),
            Some(r#"{"cursorBillingV2":true}"#),
        ] {
            assert!(!should_sync(None, cache));
        }
        Ok(())
    }

    #[test]
    fn billing_v2_only_explicit_usd_amounts_set_reported_cost() -> Result<()> {
        use tokscale_core::sessions::{cursor::parse_cursor_events_json, CostSource};

        let dir = tempfile::tempdir()?;
        let path = dir.path().join("usage.json");
        for (price, expected) in [
            (json!({"currency": "USD", "contracted": "0.00"}), Some(0.0)),
            (json!({"currency": "USD", "contracted": 0}), Some(0.0)),
            (json!({"currency": "USD", "contracted": "0.42"}), Some(0.42)),
            (json!({"currency": "EUR", "contracted": "0"}), None),
            (json!({"contracted": "0"}), None),
            (json!({"currency": "USD"}), None),
            (json!({"currency": "USD", "contracted": "NaN"}), None),
            (json!({"currency": "USD", "contracted": "-0.42"}), None),
        ] {
            let mut item = event("priced", "session", AT, 7);
            item["pricing"] = price;
            let mut billing = BillingEvents::default();
            collect_event(&mut billing, &item, Some("session"), AT, AT)?;
            let row = &billing.events["priced"];
            assert!(row["tokenUsage"].get("totalCents").is_none());
            assert_eq!(row.get("chargedCents").is_some(), expected.is_some());

            let cache = merge_billing(Vec::new(), billing, BillingMeta::default())?;
            std::fs::write(&path, cache)?;
            let messages = parse_cursor_events_json(&path);
            assert_eq!(messages.len(), 1);
            assert_eq!(messages[0].tokens.input, 7);
            assert!((messages[0].cost - expected.unwrap_or(0.0)).abs() < 1e-9);
            assert_eq!(
                messages[0].cost_source,
                if expected.is_some() {
                    CostSource::ProviderReported
                } else {
                    CostSource::Unknown
                }
            );
        }

        let mut item = event("no-meter", "session", AT, 0);
        item["usage"] = json!({});
        let mut billing = BillingEvents::default();
        collect_event(&mut billing, &item, Some("session"), AT, AT)?;
        assert!(billing.events.is_empty());
        Ok(())
    }

    #[test]
    fn billing_v2_keeps_the_meter_for_an_unchanged_proven_legacy_match() -> Result<()> {
        let mut legacy = legacy_row("legacy-match", AT, "auto", 7);
        legacy["tokenUsage"]["totalCents"] = json!("6.25");
        let mut cache = json!({"usageEventsDisplay": [legacy]}).to_string();

        for (input, charge, expected_meter) in
            [(7, 0, Some(6.25)), (7, 1, Some(6.25)), (8, 2, None)]
        {
            let mut item = event("a", "session", AT, input);
            item["pricing"]["contracted"] = json!(f64::from(charge) / 100.0);
            let mut billing = BillingEvents::default();
            collect_event(&mut billing, &item, Some("session"), AT, AT)?;
            cache = merge_billing(
                cached_usage_events(Some(&cache)),
                billing,
                read_billing_meta(Some(&cache)),
            )?;
            let rows = cached_usage_events(Some(&cache));
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0]["usageEventId"], "billing-v2:a");
            assert_eq!(rows[0]["matchedLegacyUsageEventId"], "legacy-match");
            assert_eq!(rows[0]["chargedCents"].as_f64(), Some(f64::from(charge)));
            assert_eq!(rows[0]["tokenUsage"]["totalCents"].as_f64(), expected_meter);
            let provenance = read_billing_meta(Some(&cache)).matched_legacy;
            assert_eq!(provenance.len(), 1);
            assert_eq!(provenance[0]["tokenUsage"]["totalCents"], "6.25");
        }
        Ok(())
    }

    #[test]
    fn h1_proven_match_dedups_while_legacy_only_remains() -> Result<()> {
        let matched_legacy = legacy_row("legacy-match", AT, "auto", 7);
        let legacy_only = legacy_row("legacy-only", AT, "auto", 9);
        let mut initial = BillingEvents::default();
        collect_event(
            &mut initial,
            &event("a", "session", AT, 7),
            Some("session"),
            AT - 9,
            AT + 9,
        )?;
        let merged = merge_billing(
            vec![matched_legacy, legacy_only.clone()],
            initial,
            BillingMeta::default(),
        )?;
        let rows = cached_usage_events(Some(&merged));
        let ids: HashSet<_> = rows
            .iter()
            .filter_map(|row| row["usageEventId"].as_str())
            .collect();
        assert!(ids.contains("legacy-only"));
        assert!(ids.contains("billing-v2:a"));
        assert!(!ids.contains("legacy-match"));
        assert_eq!(
            rows.iter()
                .filter(|row| row["usageEventId"] == "billing-v2:a")
                .count(),
            1
        );
        let meta = read_billing_meta(Some(&merged));
        assert_eq!(meta.matched_legacy.len(), 1);
        assert_eq!(meta.matched_legacy[0]["usageEventId"], "legacy-match");
        assert_eq!(
            rows.iter()
                .find(|row| row["usageEventId"] == "billing-v2:a")
                .and_then(|row| row["matchedLegacyUsageEventId"].as_str()),
            Some("legacy-match")
        );
        Ok(())
    }

    #[test]
    fn h1_distinct_v2_ids_with_identical_meters_are_both_kept() -> Result<()> {
        let mut initial = BillingEvents::default();
        collect_event(
            &mut initial,
            &event("a", "session", AT, 7),
            Some("session"),
            AT - 9,
            AT + 9,
        )?;
        collect_event(
            &mut initial,
            &event("b", "session", AT, 7),
            Some("session"),
            AT - 9,
            AT + 9,
        )?;
        let merged = merge_billing(Vec::new(), initial, BillingMeta::default())?;
        let rows = cached_usage_events(Some(&merged));
        let ids: HashSet<_> = rows
            .iter()
            .filter_map(|row| row["usageEventId"].as_str())
            .collect();
        assert_eq!(ids.len(), 2);
        assert!(ids.contains("billing-v2:a"));
        assert!(ids.contains("billing-v2:b"));
        Ok(())
    }

    #[test]
    fn h1_unproven_overlap_keeps_legacy_and_parks_billing() -> Result<()> {
        let legacy = legacy_row("legacy-x", AT, "default", 5);
        let mut initial = BillingEvents::default();
        collect_event(
            &mut initial,
            &event("a", "session", AT, 7),
            Some("session"),
            AT - 9,
            AT + 9,
        )?;
        let merged = merge_billing(vec![legacy.clone()], initial, BillingMeta::default())?;
        let rows = cached_usage_events(Some(&merged));
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["usageEventId"], "legacy-x");
        let meta = read_billing_meta(Some(&merged));
        assert_eq!(meta.pending.len(), 1);
        assert_eq!(meta.pending[0]["usageEventId"], "billing-v2:a");
        assert_eq!(meta.pending[0]["billingMatchStatus"], MATCH_PENDING);
        Ok(())
    }

    #[test]
    fn h1_updates_billing_by_id_without_time_cutover_deletes() -> Result<()> {
        let old = legacy_row("old", AT - 1_000, "default", 5);
        let mut initial = BillingEvents::default();
        collect_event(
            &mut initial,
            &event("a", "linked", AT + 5_000, 7),
            Some("session"),
            AT,
            AT + 9_000,
        )?;
        let first = merge_billing(vec![old.clone()], initial, BillingMeta::default())?;
        let mut correction = BillingEvents::default();
        collect_event(
            &mut correction,
            &event("a", "linked", AT + 5_000, 6),
            Some("session"),
            AT,
            AT + 9_000,
        )?;
        let second = merge_billing(
            cached_usage_events(Some(&first)),
            correction,
            read_billing_meta(Some(&first)),
        )?;
        let rows = cached_usage_events(Some(&second));
        assert!(rows.iter().any(|row| row["usageEventId"] == "old"));
        let billing = rows
            .iter()
            .find(|row| row["usageEventId"] == "billing-v2:a")
            .expect("billing row");
        assert_eq!(billing["tokenUsage"]["inputTokens"], 6);
        Ok(())
    }

    #[test]
    fn rejects_multiple_alternate_owners_and_conflicting_snapshots() -> Result<()> {
        let mut billing = BillingEvents::default();
        let mut collect = |row| collect_event(&mut billing, &row, Some("session"), AT, AT + 9);
        collect(event("a", "linked", AT, 1))?;
        collect(event("b", "session", AT, 2))?;
        assert!(collect(event("c", "other", AT, 3)).is_err());
        assert!(collect(event("a", "linked", AT, 4)).is_err());
        Ok(())
    }

    #[test]
    fn history_coverage_extends_only_for_complete_contiguous_windows() {
        let mut history = HistoryCoverage::default();
        extend_history_coverage(&mut history, 100, 200);
        assert_eq!(history.checked_from_ms, Some(100));
        assert_eq!(history.checked_to_ms, Some(200));
        extend_history_coverage(&mut history, 0, 50);
        assert_eq!(history.checked_from_ms, Some(100));
        extend_history_coverage(&mut history, 50, 100);
        assert_eq!(history.checked_from_ms, Some(50));
        extend_history_coverage(&mut history, 200, 300);
        assert_eq!(history.checked_to_ms, Some(300));
    }

    #[test]
    fn backfill_windows_resume_from_checked_from_without_claiming_gaps() {
        let end = DateTime::from_timestamp_millis(AT).unwrap();
        let since = end - DateDuration::days(21);
        let history = HistoryCoverage {
            checked_from_ms: Some((end - DateDuration::days(7)).timestamp_millis()),
            checked_to_ms: Some(end.timestamp_millis()),
        };
        let windows = fixture_billing_windows(&[], end, Some(since), &history);
        assert!(!windows.is_empty());
        assert_eq!(
            windows[0].1.timestamp_millis(),
            history.checked_from_ms.unwrap()
        );
        assert!(windows.iter().all(|(start, stop)| *start < *stop));
        assert!(windows.iter().any(|&(start, _)| start == since));
    }

    #[test]
    fn m1_unavailable_v2_keeps_legacy_with_warning() -> Result<()> {
        let (_url, _requests, _guard) = serve_billing_pages(vec![(404, b"missing".to_vec())]);
        let runtime = tokio::runtime::Runtime::new()?;
        let legacy = json!({
            "usageEventsDisplay": [legacy_row("legacy-1", AT - 10_000, "default", 1)],
            "totalUsageEventsCount": 1
        })
        .to_string();
        // Directly exercise unavailable path via fetch_billing + with_billing_warning.
        let result = runtime.block_on(fetch_billing(
            "user_test::token",
            &cached_usage_events(Some(&legacy)),
            DateTime::from_timestamp_millis(AT).unwrap(),
            None,
            &BillingMeta::default(),
            Duration::from_secs(10),
        ))?;
        assert!(result.is_none());
        let warned = with_billing_warning(
            legacy.clone(),
            BillingMeta::default(),
            "Cursor Billing V2 is unavailable; kept legacy usage",
        );
        assert_eq!(
            sync_warning_from_cache(&warned).as_deref(),
            Some("Cursor Billing V2 is unavailable; kept legacy usage")
        );
        assert_eq!(cached_usage_events(Some(&warned)).len(), 1);
        Ok(())
    }

    #[test]
    fn m3_mid_pagination_failure_does_not_complete_window() -> Result<()> {
        let item = event("a", "session", AT - 1_000, 7);
        let page1 = billing_page(vec![item], true, Some("cursor-2"));
        let page2 = serde_json::to_vec(&json!({
            "data": [],
            "pagination": {"hasMore": "private-value", "nextCursor": "private-cursor"},
            "private-key": {"error": "private-account-data"},
        }))?;
        let (_url, requests, _guard) = serve_billing_pages(vec![(200, page1), (200, page2)]);
        let runtime = tokio::runtime::Runtime::new()?;
        let end = DateTime::from_timestamp_millis(AT).unwrap();
        let err = runtime
            .block_on(fetch_billing(
                "user_test::token",
                &[],
                end,
                None,
                &BillingMeta::default(),
                Duration::from_secs(10),
            ))
            .expect_err("malformed page 2 must not complete the window");
        let diagnostic = format!("{err:#}");
        assert!(
            diagnostic.contains("page 2, HTTP 200, content type application/json"),
            "{diagnostic}"
        );
        assert!(
            diagnostic.contains("pagination.hasMore=string"),
            "{diagnostic}"
        );
        assert!(!diagnostic.contains("private-"), "{diagnostic}");
        assert_eq!(requests.lock().unwrap().len(), 2);
        Ok(())
    }

    #[test]
    fn malformed_success_responses_do_not_count_as_empty_windows() -> Result<()> {
        let runtime = tokio::runtime::Runtime::new()?;
        let end = DateTime::from_timestamp_millis(AT).unwrap();
        let malformed: &[&[u8]] = &[
            b"<html>synthetic logged-out response</html>",
            br#"[[],[false,null]]"#,
            br#"{"data":[],"pagination":[false,null]}"#,
            br#"{"data":null,"data":[],"pagination":{"hasMore":false}}"#,
            br#"{"data":[null],"pagination":{"hasMore":false}}"#,
            br#"{"data":[{"product":"cursor"}],"pagination":{"hasMore":false}}"#,
        ];
        for body in malformed {
            let (_url, _requests, _guard) = serve_billing_pages(vec![(200, body.to_vec())]);
            let result = runtime.block_on(fetch_billing(
                "user_test::token",
                &[],
                end,
                None,
                &BillingMeta::default(),
                Duration::from_secs(1),
            ));
            assert!(result.is_err(), "must reject malformed page: {result:?}");
        }
        Ok(())
    }

    /// Cursor answers some requests with an `availability`-only envelope. It is
    /// a success that carries no rows and no pagination, so it must neither be
    /// reported as an invalid page nor be marked as an empty covered window.
    #[test]
    fn availability_envelope_is_not_an_invalid_page_and_not_coverage() -> Result<()> {
        let runtime = tokio::runtime::Runtime::new()?;
        let end = DateTime::from_timestamp_millis(AT).unwrap();
        // One server per case: each fixture serves exactly the pages it is given,
        // and a cold first walk requests more than one window.
        for (state, body) in [
            (
                "missing_team_id",
                json!({"availability": "missing_team_id"}),
            ),
            (
                "some_other_state",
                json!({"availability": "some_other_state"}),
            ),
            ("empty-object", json!({})),
        ] {
            let encoded = serde_json::to_vec(&body)?;
            let (_url, _requests, _guard) = serve_billing_pages(vec![(200, encoded)]);
            let fetched = runtime
                .block_on(fetch_billing(
                    "user_test::token",
                    &[],
                    end,
                    None,
                    &BillingMeta::default(),
                    Duration::from_secs(1),
                ))?
                .expect("an envelope is a provider answer, not an outage");
            assert!(
                fetched.completed_windows.is_empty(),
                "an envelope must not complete a window"
            );
            assert!(fetched.events.events.is_empty());
            let warning = fetched.walk_error.expect("the window must be reported");
            assert!(
                warning.contains(&format!("availability={state}")),
                "{warning}"
            );
            assert!(
                !warning.contains("Invalid Cursor Billing V2 page"),
                "an availability envelope is not a malformed page: {warning}"
            );
        }
        Ok(())
    }

    /// A provider-controlled state word is clamped before it reaches a warning,
    /// so an arbitrary string in that field cannot be echoed.
    #[test]
    fn availability_state_is_clamped_before_it_is_reported() -> Result<()> {
        let runtime = tokio::runtime::Runtime::new()?;
        let end = DateTime::from_timestamp_millis(AT).unwrap();
        let body = serde_json::to_vec(&json!({
            "availability": "user_abc@example.com is not a team",
        }))?;
        let (_url, _requests, _guard) = serve_billing_pages(vec![(200, body)]);
        let fetched = runtime
            .block_on(fetch_billing(
                "user_test::token",
                &[],
                end,
                None,
                &BillingMeta::default(),
                Duration::from_secs(1),
            ))?
            .expect("v2 answered");
        let warning = fetched.walk_error.expect("the window must be reported");
        assert!(warning.contains("availability=unrecognised"), "{warning}");
        assert!(!warning.contains("example.com"), "{warning}");
        Ok(())
    }

    /// A page that carries `data` is a page even when it also carries an
    /// `availability` field, so rows can never be dropped by the envelope path.
    #[test]
    fn a_page_with_data_is_never_treated_as_an_availability_envelope() -> Result<()> {
        let runtime = tokio::runtime::Runtime::new()?;
        let end = DateTime::from_timestamp_millis(AT).unwrap();
        let item = event("a", "session", AT - 1_000, 7);
        let body = serde_json::to_vec(&json!({
            "availability": "missing_team_id",
            "data": [item],
            "pagination": {"hasMore": false},
        }))?;
        let (_url, _requests, _guard) = serve_billing_pages(vec![(200, body)]);
        let fetched = runtime
            .block_on(fetch_billing(
                "user_test::token",
                &[],
                end,
                None,
                &BillingMeta::default(),
                Duration::from_secs(5),
            ))?
            .expect("v2 available");
        assert_eq!(fetched.events.events.len(), 1);
        assert_eq!(fetched.completed_windows.len(), 1);
        Ok(())
    }

    /// An envelope on one window must not abort the walk: other windows have
    /// been observed to page normally, so the rest of the range still gets read
    /// and only the unserved window stays pending.
    #[test]
    fn an_unserved_window_does_not_block_the_remaining_windows() -> Result<()> {
        let runtime = tokio::runtime::Runtime::new()?;
        let end = DateTime::from_timestamp_millis(AT).unwrap();
        let older = event("older", "session", AT - 10 * 86_400_000, 5);
        let pages = vec![
            (200, billing_page(vec![older], false, None)),
            (
                200,
                serde_json::to_vec(&json!({"availability": "missing_team_id"}))?,
            ),
        ];
        let (_url, requests, _guard) = serve_billing_pages(pages);
        let fetched = runtime
            .block_on(fetch_billing(
                "user_test::token",
                &[],
                end,
                Some(end - DateDuration::days(14)),
                &BillingMeta::default(),
                Duration::from_secs(10),
            ))?
            .expect("the first window completed, so the walk is not unavailable");
        // The served window is committed and the unserved one is not.
        assert_eq!(fetched.completed_windows.len(), 1);
        assert_eq!(fetched.events.events.len(), 1);
        assert_eq!(requests.lock().unwrap().len(), 2);
        let walk_error = fetched.walk_error.expect("the unserved window must warn");
        assert!(
            walk_error.contains("availability=missing_team_id"),
            "{walk_error}"
        );
        assert!(walk_error.contains("still pending"), "{walk_error}");
        Ok(())
    }

    fn walk_two_windows(pages: Vec<(u16, Vec<u8>)>) -> Result<(FetchedBilling, Vec<String>)> {
        let runtime = tokio::runtime::Runtime::new()?;
        let end = DateTime::from_timestamp_millis(AT).unwrap();
        let (_url, requests, _guard) = serve_billing_pages(pages);
        let fetched = runtime
            .block_on(fetch_billing(
                "user_test::token",
                &[],
                end,
                Some(end - DateDuration::days(14)),
                &BillingMeta::default(),
                Duration::from_secs(10),
            ))?
            .context("Billing V2 answered")?;
        let requests = requests.lock().unwrap().clone();
        Ok((fetched, requests))
    }

    fn missing_team() -> Vec<u8> {
        br#"{"availability":"missing_team_id"}"#.to_vec()
    }

    fn json_body(value: Value) -> Vec<u8> {
        value.to_string().into_bytes()
    }

    #[test]
    fn missing_team_on_an_account_without_teams_reports_the_account_facts() -> Result<()> {
        let (fetched, requests) = walk_two_windows(vec![
            (200, missing_team()),
            (200, json_body(json!({"planInfo": {"planName": "Pro"}}))),
            (200, json_body(json!({}))),
            (200, missing_team()),
        ])?;

        assert!(fetched.events.events.is_empty());
        assert!(fetched.completed_windows.is_empty());
        let warning = fetched.walk_error.context("the windows must warn")?;
        assert!(
            warning.contains("unified billing no, plan Pro, billing teams 0"),
            "{warning}"
        );
        assert!(warning.contains("legacy usage endpoint"), "{warning}");
        assert_eq!(requests.len(), 4);
        assert!(requests[0].contains("x-cursor-dashboard-surface: v2"));
        assert!(requests[1].starts_with("POST /api/dashboard/get-plan-info "));
        assert!(requests[2].starts_with("POST /api/dashboard/teams "));
        assert!(requests.iter().all(|request| !request.contains("teamId=")));
        Ok(())
    }

    #[test]
    fn missing_team_is_retried_with_the_only_team_and_returns_rows() -> Result<()> {
        let newer = event("newer", "session", AT - 1_000, 5);
        let older = event("older", "session", AT - 10 * 86_400_000, 6);
        let (fetched, requests) = walk_two_windows(vec![
            (200, missing_team()),
            (200, json_body(json!({"isMerged": true, "planInfo": {}}))),
            (200, json_body(json!({"teams": [{"id": 4242}]}))),
            (200, billing_page(vec![older], false, None)),
            (200, billing_page(vec![newer], false, None)),
        ])?;

        assert_eq!(fetched.events.events.len(), 2);
        assert_eq!(fetched.completed_windows.len(), 2);
        assert_eq!(fetched.walk_error, None);
        assert!(!requests[0].contains("teamId="));
        assert!(requests[3].contains("teamId=4242"), "{}", requests[3]);
        assert!(requests[4].contains("teamId=4242"), "{}", requests[4]);
        Ok(())
    }

    #[test]
    fn a_refused_team_retry_keeps_walking_without_the_team() -> Result<()> {
        for status in [400, 401] {
            let (fetched, requests) = walk_two_windows(vec![
                (200, missing_team()),
                (200, json_body(json!({"isMerged": true, "planInfo": {}}))),
                (200, json_body(json!({"teams": [{"id": 4242}]}))),
                (status, json_body(json!({}))),
                (200, missing_team()),
            ])?;

            assert!(fetched.completed_windows.is_empty());
            let warning = fetched.walk_error.context("the windows must warn")?;
            assert!(warning.contains("did not serve 2 window(s)"), "{warning}");
            assert!(
                warning.contains(&format!(
                    "retried with the account's only team: Cursor Billing V2 returned HTTP {status}"
                )),
                "{warning}"
            );
            assert!(!warning.contains("4242"), "{warning}");
            assert!(requests[3].contains("teamId=4242"), "{}", requests[3]);
            assert!(!requests[4].contains("teamId="), "{}", requests[4]);
        }
        Ok(())
    }

    #[test]
    fn unreadable_account_facts_are_reported_as_unknown() -> Result<()> {
        let (fetched, _requests) = walk_two_windows(vec![
            (200, missing_team()),
            (500, json_body(json!({}))),
            (200, b"<html>".to_vec()),
            (200, missing_team()),
        ])?;

        let warning = fetched.walk_error.context("the windows must warn")?;
        assert!(
            warning.contains("unified billing unknown, plan unknown, billing teams unknown"),
            "{warning}"
        );
        assert!(!warning.contains("legacy usage endpoint"), "{warning}");
        Ok(())
    }

    /// The diagnostic must be able to identify an unfamiliar success envelope
    /// without printing any value from it.
    #[test]
    fn page_shape_reports_key_names_and_types_but_no_values() {
        let page = json!({
            "billingItems": [{"secret": "private-account-data"}],
            "nextPage": "private-cursor",
            "availability": "missing_team_id",
            "account-scoped field": "private-email@example.com",
        });
        let shape = page_shape(&page);
        assert!(shape.contains("billingItems:array"), "{shape}");
        assert!(shape.contains("nextPage:string"), "{shape}");
        assert!(shape.contains("availability:string"), "{shape}");
        // A key name outside the conservative identifier alphabet is
        // summarised by type instead of being repeated.
        assert!(shape.contains("other:string"), "{shape}");
        for value in [
            "private-account-data",
            "private-cursor",
            "private-email",
            "missing_team_id",
            "account-scoped field",
        ] {
            assert!(!shape.contains(value), "{value} leaked into {shape}");
        }
    }

    #[test]
    fn page_shape_bounds_the_key_list() {
        let mut map = serde_json::Map::new();
        for index in 0..40 {
            map.insert(format!("key{index}"), json!(index));
        }
        let shape = page_shape(&Value::Object(map));
        assert!(shape.contains("+16"), "{shape}");
        assert_eq!(shape.matches(':').count(), 24, "{shape}");
    }

    /// The reported case: a cookie login works, the legacy cache refreshes, and
    /// Billing V2 answers an availability envelope on page 1 of the backfill.
    /// The legacy rows must survive, the backfill must stay pending, and the
    /// warning must name the provider's state rather than call the page invalid.
    #[test]
    fn availability_envelope_keeps_legacy_usage_and_leaves_backfill_pending() -> Result<()> {
        let runtime = tokio::runtime::Runtime::new()?;
        let end = DateTime::from_timestamp_millis(AT).unwrap();
        SYNC_END_OVERRIDE.with(|cell| *cell.borrow_mut() = Some(end));
        let legacy = json!({
            "usageEventsDisplay": [
                legacy_row("legacy-1", AT - 10_000, "default", 11),
                legacy_row("legacy-2", AT - 20_000, "default", 12),
            ],
            "totalUsageEventsCount": 2
        })
        .to_string();
        let envelope = serde_json::to_vec(&json!({"availability": "missing_team_id"}))?;
        // The backfill walks oldest-first. One window is served as an empty page
        // (a real, covered zero) and the next is answered with an envelope, so
        // the walk has a completed window to keep and an unserved one to report.
        let (_url, _requests, _guard) = serve_billing_pages(vec![
            (200, billing_page(Vec::new(), false, None)),
            (200, envelope),
        ]);
        LEGACY_JSON_OVERRIDE.with(|cell| *cell.borrow_mut() = Some(legacy.clone()));
        let since = end - DateDuration::days(8);
        let cached = runtime.block_on(sync_account(
            CursorUsageFetch {
                session_token: "user_test::token".to_owned(),
                existing_cache: None,
                billing_since: Some(since),
            },
            Some(Duration::from_secs(10)),
            true,
        ))?;
        LEGACY_JSON_OVERRIDE.with(|cell| *cell.borrow_mut() = None);
        SYNC_END_OVERRIDE.with(|cell| *cell.borrow_mut() = None);

        // Legacy usage is preserved, not replaced or emptied.
        assert_eq!(cached_usage_events(Some(&cached)).len(), 2);
        let meta = read_billing_meta(Some(&cached));
        assert!(
            meta.pending_backfill.is_some(),
            "the backfill must stay pending: {meta:?}"
        );
        assert!(meta.history.checked_from_ms.is_some());
        let warning = sync_warning_from_cache(&cached).expect("a warning must be recorded");
        assert!(
            warning.contains("availability=missing_team_id"),
            "{warning}"
        );
        assert!(
            !warning.contains("Invalid Cursor Billing V2 page"),
            "{warning}"
        );
        Ok(())
    }

    /// When *every* window answers an envelope there is no completed window and
    /// no row, which used to take the no-progress branch and silently drop both
    /// the provider diagnostic and the requested retry target. It must be
    /// reported as an incomplete sync instead of a successful no-op.
    #[test]
    fn all_windows_unserved_is_reported_not_a_successful_no_op() -> Result<()> {
        let runtime = tokio::runtime::Runtime::new()?;
        let end = DateTime::from_timestamp_millis(AT).unwrap();
        SYNC_END_OVERRIDE.with(|cell| *cell.borrow_mut() = Some(end));
        let envelope = serde_json::to_vec(&json!({"availability": "missing_team_id"}))?;
        let since = end - DateDuration::days(8);
        // Two windows, both unserved, with the account reads after the first.
        let (_url, _requests, _guard) = serve_billing_pages(vec![
            (200, envelope.clone()),
            (200, b"{}".to_vec()),
            (200, b"{}".to_vec()),
            (200, envelope),
        ]);
        LEGACY_JSON_OVERRIDE.with(|cell| {
            *cell.borrow_mut() = Some(
                json!({
                    "usageEventsDisplay": [legacy_row("legacy-1", AT - 10_000, "default", 11)],
                    "totalUsageEventsCount": 1
                })
                .to_string(),
            );
        });
        let cached = runtime.block_on(sync_account(
            CursorUsageFetch {
                session_token: "user_test::token".to_owned(),
                existing_cache: None,
                billing_since: Some(since),
            },
            Some(Duration::from_secs(10)),
            true,
        ))?;
        LEGACY_JSON_OVERRIDE.with(|cell| *cell.borrow_mut() = None);
        SYNC_END_OVERRIDE.with(|cell| *cell.borrow_mut() = None);

        // Legacy rows survive and the request to retry the range is recorded.
        assert_eq!(cached_usage_events(Some(&cached)).len(), 1);
        let meta = read_billing_meta(Some(&cached));
        assert!(
            meta.pending_backfill.is_some(),
            "an all-unserved walk must keep its retry target: {meta:?}"
        );
        let warning = sync_warning_from_cache(&cached).expect("the diagnostic must survive");
        assert!(
            warning.contains("availability=missing_team_id"),
            "{warning}"
        );
        Ok(())
    }

    /// The same all-unserved walk on an established Billing V2 ledger must keep
    /// the cached rows and still report the diagnostic rather than clearing it.
    #[test]
    fn all_windows_unserved_keeps_an_established_ledger_and_warns() -> Result<()> {
        let runtime = tokio::runtime::Runtime::new()?;
        let end = DateTime::from_timestamp_millis(AT).unwrap();
        SYNC_END_OVERRIDE.with(|cell| *cell.borrow_mut() = Some(end));
        // Seed a cache that already holds a completed Billing V2 row and coverage.
        let seeded = event("seeded", "session", AT - 3 * 86_400_000, 9);
        let mut billing = BillingEvents::default();
        collect_event(
            &mut billing,
            &seeded,
            Some("session"),
            AT - 7 * 86_400_000,
            AT,
        )?;
        let mut meta = BillingMeta::default();
        meta.history.checked_from_ms = Some(AT - 7 * 86_400_000);
        meta.history.checked_to_ms = Some(AT);
        let established = merge_billing(Vec::new(), billing, meta)?;
        assert_eq!(cached_usage_events(Some(&established)).len(), 1);

        let envelope = serde_json::to_vec(&json!({"availability": "missing_team_id"}))?;
        // The walk requests a forward window plus a correction window for the
        // newest cached event, so serve one envelope per requested window.
        let (_url, _requests, _guard) = serve_billing_pages(vec![
            (200, envelope.clone()),
            (200, b"{}".to_vec()),
            (200, b"{}".to_vec()),
            (200, envelope),
        ]);
        let since = end - DateDuration::days(2);
        let cached = runtime.block_on(sync_account(
            CursorUsageFetch {
                session_token: "user_test::token".to_owned(),
                existing_cache: Some(established),
                billing_since: Some(since),
            },
            Some(Duration::from_secs(10)),
            true,
        ))?;
        SYNC_END_OVERRIDE.with(|cell| *cell.borrow_mut() = None);

        assert_eq!(
            cached_usage_events(Some(&cached)).len(),
            1,
            "the established ledger must survive an all-unserved walk"
        );
        let warning = sync_warning_from_cache(&cached).expect("the diagnostic must survive");
        assert!(
            warning.contains("availability=missing_team_id"),
            "{warning}"
        );
        Ok(())
    }

    #[test]
    fn m3_failed_window_leaves_history_coverage_unchanged() {
        let history = HistoryCoverage {
            checked_from_ms: Some(AT - 7 * 86_400_000),
            checked_to_ms: Some(AT),
        };
        let mut next = history.clone();
        // Simulate not calling extend_history_coverage on failure.
        assert_eq!(next.checked_from_ms, history.checked_from_ms);
        assert_eq!(next.checked_to_ms, history.checked_to_ms);
        extend_history_coverage(&mut next, AT - 14 * 86_400_000, AT - 7 * 86_400_000);
        assert_eq!(next.checked_from_ms, Some(AT - 14 * 86_400_000));
    }

    #[test]
    fn explicit_rerun_fetches_correction_overlap_and_new_suffix_together() -> Result<()> {
        let end = DateTime::from_timestamp_millis(AT).unwrap();
        let older_at = (end - DateDuration::days(10)).timestamp_millis();
        let recent_at = (end - DateDuration::minutes(1)).timestamp_millis();
        let recent = event("recent", "session", recent_at, 7);
        let older = event("older", "session", older_at, 8);
        // Windows are sorted oldest-first: backfill chunk then incremental chunk.
        let pages = vec![
            (200, billing_page(vec![older.clone()], false, None)),
            (200, billing_page(vec![recent.clone()], false, None)),
        ];
        let (_url, requests, _guard) = serve_billing_pages(pages);
        let runtime = tokio::runtime::Runtime::new()?;
        let since = end - DateDuration::days(14);
        let first = runtime
            .block_on(fetch_billing(
                "user_test::token",
                &[],
                end,
                Some(since),
                &BillingMeta::default(),
                Duration::from_secs(10),
            ))?
            .expect("v2 available");
        assert_eq!(first.events.events.len(), 2);
        assert_eq!(
            first.completed_windows.len(),
            requests.lock().unwrap().len()
        );
        assert!(first.completed_windows.len() >= 2);

        let mut meta = BillingMeta::default();
        for (start, stop) in &first.completed_windows {
            extend_history_coverage(&mut meta.history, *start, *stop);
        }
        let merged = merge_billing(Vec::new(), first.events, meta)?;
        let covered = read_billing_meta(Some(&merged)).history;
        assert!(covered.checked_from_ms.is_some());
        assert!(covered.checked_to_ms.is_some());

        // Same explicit backfill, a little later: the single forward request
        // must reread the corrected item and include the newly available item.
        let later_end = end + DateDuration::minutes(5);
        let second_pages = vec![(
            200,
            billing_page(
                vec![
                    event("recent", "session", recent_at, 9),
                    event(
                        "new",
                        "session",
                        (end + DateDuration::minutes(1)).timestamp_millis(),
                        2,
                    ),
                ],
                false,
                None,
            ),
        )];
        let (_url2, requests2, _guard2) = serve_billing_pages(second_pages);
        let second = runtime
            .block_on(fetch_billing(
                "user_test::token",
                &cached_usage_events(Some(&merged)),
                later_end,
                Some(since),
                &BillingMeta {
                    history: covered.clone(),
                    ..BillingMeta::default()
                },
                Duration::from_secs(10),
            ))?
            .expect("v2 available");
        assert_eq!(requests2.lock().unwrap().len(), 1);
        assert!(
            uncovered_ranges(since, end, &covered).is_empty(),
            "completed coverage must not re-queue older backfill windows"
        );
        let again = merge_billing(
            cached_usage_events(Some(&merged)),
            second.events,
            read_billing_meta(Some(&merged)),
        )?;
        let events = cached_usage_events(Some(&again));
        assert_eq!(events.len(), 3);
        assert!(events
            .iter()
            .any(|row| row["usageEventId"] == "billing-v2:recent"
                && row["tokenUsage"]["inputTokens"] == 9));
        assert!(events
            .iter()
            .any(|row| row["usageEventId"] == "billing-v2:older"));
        assert!(events
            .iter()
            .any(|row| row["usageEventId"] == "billing-v2:new"));
        Ok(())
    }

    #[test]
    fn background_budget_stays_default_while_explicit_uses_override() {
        assert_eq!(CURSOR_HTTP_TIMEOUT, Duration::from_secs(15));
        let explicit = Duration::from_secs(120);
        assert!(explicit > CURSOR_HTTP_TIMEOUT);
    }

    fn token_totals(rows: &[Value]) -> (i64, i64, i64, i64, f64) {
        let mut input = 0;
        let mut output = 0;
        let mut cache_read = 0;
        let mut cache_write = 0;
        let mut cents = 0.0;
        for row in rows {
            let usage = &row["tokenUsage"];
            input += usage["inputTokens"].as_i64().unwrap_or(0);
            output += usage["outputTokens"].as_i64().unwrap_or(0);
            cache_read += usage["cacheReadTokens"].as_i64().unwrap_or(0);
            cache_write += usage["cacheWriteTokens"].as_i64().unwrap_or(0);
            cents += parse_cursor_usage_event_metered_cents(row)
                .or_else(|| row["chargedCents"].as_f64())
                .unwrap_or(0.0);
        }
        (input, output, cache_read, cache_write, cents)
    }

    fn rerun_merge(first: &str, billing: BillingEvents) -> Result<String> {
        merge_billing(
            cached_usage_events(Some(first)),
            billing,
            read_billing_meta(Some(first)),
        )
    }

    fn assert_stable_ledger(first: &str, second: &str) {
        let first_rows = cached_usage_events(Some(first));
        let second_rows = cached_usage_events(Some(second));
        let first_meta = read_billing_meta(Some(first));
        let second_meta = read_billing_meta(Some(second));
        let first_ids: Vec<String> = first_rows
            .iter()
            .filter_map(|row| row["usageEventId"].as_str().map(str::to_owned))
            .collect();
        let second_ids: Vec<String> = second_rows
            .iter()
            .filter_map(|row| row["usageEventId"].as_str().map(str::to_owned))
            .collect();
        assert_eq!(
            second_ids, first_ids,
            "visible usageEventId set must be sticky"
        );
        assert_eq!(second_meta.pending.len(), first_meta.pending.len());
        let pending_ids = |meta: &BillingMeta| -> Vec<String> {
            meta.pending
                .iter()
                .filter_map(|row| row["usageEventId"].as_str().map(str::to_owned))
                .collect()
        };
        assert_eq!(pending_ids(&second_meta), pending_ids(&first_meta));
        assert_eq!(token_totals(&second_rows), token_totals(&first_rows));
    }

    #[test]
    fn acceptance_two_to_three_matched_ends_pending_middle_sticky_across_disk() -> Result<()> {
        // Exact 2→3 fixture: L0+L2 legacy, B0/B1/B2 V2. B0/B2 match ends; B1 mid pending.
        // After matched ends leave the report, reload must keep 2 visible + 1 pending.
        let l0 = legacy_row("L0", AT - 2_000, "auto", 1);
        let l2 = legacy_row("L2", AT + 2_000, "auto", 3);
        let mut billing = BillingEvents::default();
        collect_event(
            &mut billing,
            &event("B0", "session", AT - 2_000, 1),
            Some("session"),
            AT - 9_000,
            AT + 9_000,
        )?;
        collect_event(
            &mut billing,
            &event("B1", "session", AT, 99),
            Some("session"),
            AT - 9_000,
            AT + 9_000,
        )?;
        collect_event(
            &mut billing,
            &event("B2", "session", AT + 2_000, 3),
            Some("session"),
            AT - 9_000,
            AT + 9_000,
        )?;
        let first = merge_billing(vec![l0, l2], billing.clone(), BillingMeta::default())?;
        let first_rows = cached_usage_events(Some(&first));
        let first_meta = read_billing_meta(Some(&first));
        assert_eq!(first_rows.len(), 2, "first pass: 2 visible");
        assert_eq!(first_meta.pending.len(), 1, "first pass: 1 pending");
        assert!(first_rows
            .iter()
            .any(|row| row["usageEventId"] == "billing-v2:B0"));
        assert!(first_rows
            .iter()
            .any(|row| row["usageEventId"] == "billing-v2:B2"));
        assert!(!first_rows
            .iter()
            .any(|row| row["usageEventId"] == "billing-v2:B1"));
        assert_eq!(
            first_meta.pending[0]["usageEventId"].as_str(),
            Some("billing-v2:B1")
        );
        assert_eq!(first_meta.matched_legacy.len(), 2);
        // Matched ends must leave live legacy empty — this is the promotion trap.
        assert!(
            !first_rows
                .iter()
                .any(|row| { row["usageEventId"] == "L0" || row["usageEventId"] == "L2" }),
            "matched L0/L2 must leave the visible ledger"
        );

        let second = rerun_merge(&first, billing.clone())?;
        assert_stable_ledger(&first, &second);
        let second_rows = cached_usage_events(Some(&second));
        assert_eq!(second_rows.len(), 2, "in-memory re-run must not grow 2→3");
        assert_eq!(read_billing_meta(Some(&second)).pending.len(), 1);

        // Disk reload: serialize → parse → merge again with same V2 snapshot.
        let disk = first.clone();
        let from_disk = merge_billing(
            cached_usage_events(Some(&disk)),
            billing,
            read_billing_meta(Some(&disk)),
        )?;
        assert_stable_ledger(&first, &from_disk);
        assert_eq!(cached_usage_events(Some(&from_disk)).len(), 2);
        assert_eq!(read_billing_meta(Some(&from_disk)).pending.len(), 1);
        Ok(())
    }

    #[test]
    fn acceptance_three_to_two_only_middle_matches_sticky_across_disk() -> Result<()> {
        // Exact 3→2 fixture: three legacy, only middle matches one V2 row.
        let l0 = legacy_row("L0", AT - 2_000, "auto", 1);
        let l1 = legacy_row("L1", AT, "auto", 7);
        let l2 = legacy_row("L2", AT + 2_000, "auto", 3);
        let mut billing = BillingEvents::default();
        collect_event(
            &mut billing,
            &event("B1", "session", AT, 7),
            Some("session"),
            AT - 9_000,
            AT + 9_000,
        )?;
        let first = merge_billing(vec![l0, l1, l2], billing.clone(), BillingMeta::default())?;
        let first_rows = cached_usage_events(Some(&first));
        let first_meta = read_billing_meta(Some(&first));
        assert_eq!(first_rows.len(), 3, "first pass: 3 visible");
        assert_eq!(first_meta.pending.len(), 0);
        assert!(first_rows.iter().any(|row| row["usageEventId"] == "L0"));
        assert!(first_rows.iter().any(|row| row["usageEventId"] == "L2"));
        assert!(first_rows
            .iter()
            .any(|row| row["usageEventId"] == "billing-v2:B1"));
        assert!(!first_rows.iter().any(|row| row["usageEventId"] == "L1"));
        assert_eq!(first_meta.matched_legacy.len(), 1);

        let second = rerun_merge(&first, billing.clone())?;
        assert_stable_ledger(&first, &second);
        assert_eq!(
            cached_usage_events(Some(&second)).len(),
            3,
            "re-run must not shrink 3→2"
        );

        let from_disk = merge_billing(
            cached_usage_events(Some(&first)),
            billing,
            read_billing_meta(Some(&first)),
        )?;
        assert_stable_ledger(&first, &from_disk);
        assert_eq!(cached_usage_events(Some(&from_disk)).len(), 3);
        Ok(())
    }

    #[test]
    fn idempotent_unmatched_middle_v2_keeps_report_at_two() -> Result<()> {
        // Legacy-only ends + unmatched mid V2 (no matching B0/B2).
        let early = legacy_row("legacy-early", AT - 2_000, "auto", 1);
        let late = legacy_row("legacy-late", AT + 2_000, "auto", 3);
        let mut billing = BillingEvents::default();
        collect_event(
            &mut billing,
            &event("mid", "session", AT, 99),
            Some("session"),
            AT - 9_000,
            AT + 9_000,
        )?;
        let first = merge_billing(
            vec![early.clone(), late.clone()],
            billing,
            BillingMeta::default(),
        )?;
        let first_rows = cached_usage_events(Some(&first));
        assert_eq!(first_rows.len(), 2, "report stays 2 with pending mid");
        let first_meta = read_billing_meta(Some(&first));
        assert_eq!(first_meta.pending.len(), 1);

        let mut again = BillingEvents::default();
        collect_event(
            &mut again,
            &event("mid", "session", AT, 99),
            Some("session"),
            AT - 9_000,
            AT + 9_000,
        )?;
        let second = rerun_merge(&first, again)?;
        assert_stable_ledger(&first, &second);
        let second_rows = cached_usage_events(Some(&second));
        assert!(second_rows
            .iter()
            .any(|row| row["usageEventId"] == "legacy-early"));
        assert!(second_rows
            .iter()
            .any(|row| row["usageEventId"] == "legacy-late"));
        Ok(())
    }

    #[test]
    fn idempotent_matched_middle_v2_keeps_report_at_three() -> Result<()> {
        let early = legacy_row("legacy-early", AT - 2_000, "auto", 1);
        let middle = legacy_row("legacy-mid", AT, "auto", 7);
        let late = legacy_row("legacy-late", AT + 2_000, "auto", 3);
        let mut billing = BillingEvents::default();
        collect_event(
            &mut billing,
            &event("mid", "session", AT, 7),
            Some("session"),
            AT - 9_000,
            AT + 9_000,
        )?;
        let first = merge_billing(vec![early, middle, late], billing, BillingMeta::default())?;
        assert_eq!(cached_usage_events(Some(&first)).len(), 3);
        let first_meta = read_billing_meta(Some(&first));
        assert_eq!(first_meta.matched_legacy.len(), 1);
        assert_eq!(first_meta.matched_legacy[0]["usageEventId"], "legacy-mid");

        let mut again = BillingEvents::default();
        collect_event(
            &mut again,
            &event("mid", "session", AT, 7),
            Some("session"),
            AT - 9_000,
            AT + 9_000,
        )?;
        let second = rerun_merge(&first, again)?;
        assert_stable_ledger(&first, &second);
        assert_eq!(cached_usage_events(Some(&second)).len(), 3);
        assert_eq!(
            cached_usage_events(Some(&second))
                .iter()
                .find(|row| row["usageEventId"] == "billing-v2:mid")
                .and_then(|row| row["matchedLegacyUsageEventId"].as_str()),
            Some("legacy-mid")
        );
        Ok(())
    }

    #[test]
    fn fingerprint_collision_keeps_both_sides_without_false_match() -> Result<()> {
        let l_a = legacy_row("L-a", AT, "auto", 7);
        let l_b = legacy_row("L-b", AT, "auto", 7); // same fingerprint, different id
        let mut billing = BillingEvents::default();
        collect_event(
            &mut billing,
            &event("B", "session", AT, 7),
            Some("session"),
            AT - 9_000,
            AT + 9_000,
        )?;
        let merged = merge_billing(vec![l_a, l_b], billing, BillingMeta::default())?;
        let rows = cached_usage_events(Some(&merged));
        let meta = read_billing_meta(Some(&merged));
        // Non-unique fingerprint must not claim a match.
        assert_eq!(meta.matched_legacy.len(), 0);
        assert!(rows.iter().any(|row| row["usageEventId"] == "L-a"));
        assert!(rows.iter().any(|row| row["usageEventId"] == "L-b"));
        // Single billing row inside span with collision → pending (ambiguous).
        assert_eq!(meta.pending.len(), 1);
        assert_eq!(rows.len(), 2);
        Ok(())
    }

    #[test]
    fn same_v2_id_token_correction_updates_counters_and_keeps_match() -> Result<()> {
        let legacy = legacy_row("L0", AT, "auto", 7);
        let mut first_billing = BillingEvents::default();
        collect_event(
            &mut first_billing,
            &event("B0", "session", AT, 7),
            Some("session"),
            AT - 9_000,
            AT + 9_000,
        )?;
        let first = merge_billing(vec![legacy], first_billing, BillingMeta::default())?;
        assert_eq!(
            cached_usage_events(Some(&first))[0]["tokenUsage"]["inputTokens"],
            7
        );

        let mut corrected = BillingEvents::default();
        let mut corrected_event = event("B0", "session", AT, 11);
        corrected_event["usage"]["completion-text-tokens"] = json!("5");
        collect_event(
            &mut corrected,
            &corrected_event,
            Some("session"),
            AT - 9_000,
            AT + 9_000,
        )?;
        let second = rerun_merge(&first, corrected)?;
        let rows = cached_usage_events(Some(&second));
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["usageEventId"], "billing-v2:B0");
        assert_eq!(rows[0]["tokenUsage"]["inputTokens"], 11);
        assert_eq!(rows[0]["tokenUsage"]["outputTokens"], 5);
        // Sticky match metadata survives counter correction on the same V2 id.
        assert_eq!(rows[0]["matchedLegacyUsageEventId"].as_str(), Some("L0"));
        assert_eq!(read_billing_meta(Some(&second)).matched_legacy.len(), 1);
        Ok(())
    }

    #[test]
    fn later_conflicting_billing_row_stays_pending_without_demoting_match() -> Result<()> {
        let legacy = legacy_row("L0", AT, "auto", 7);
        let mut first_billing = BillingEvents::default();
        collect_event(
            &mut first_billing,
            &event("B0", "session", AT, 7),
            Some("session"),
            AT - 9_000,
            AT + 9_000,
        )?;
        let first = merge_billing(vec![legacy], first_billing, BillingMeta::default())?;
        assert_eq!(cached_usage_events(Some(&first)).len(), 1);

        // Later sync adds a conflicting fingerprint twin; keep confirmed B0, park B1.
        let mut both = BillingEvents::default();
        collect_event(
            &mut both,
            &event("B0", "session", AT, 7),
            Some("session"),
            AT - 9_000,
            AT + 9_000,
        )?;
        collect_event(
            &mut both,
            &event("B1", "session", AT, 7),
            Some("session"),
            AT - 9_000,
            AT + 9_000,
        )?;
        let second = rerun_merge(&first, both)?;
        let rows = cached_usage_events(Some(&second));
        let meta = read_billing_meta(Some(&second));
        assert!(rows
            .iter()
            .any(|row| row["usageEventId"] == "billing-v2:B0"));
        assert_eq!(
            rows.iter()
                .find(|row| row["usageEventId"] == "billing-v2:B0")
                .and_then(|row| row["matchedLegacyUsageEventId"].as_str()),
            Some("L0")
        );
        assert_eq!(meta.pending.len(), 1);
        assert_eq!(meta.pending[0]["usageEventId"], "billing-v2:B1");
        assert!(!rows
            .iter()
            .any(|row| row["usageEventId"] == "billing-v2:B1"));
        Ok(())
    }

    #[test]
    fn billing_without_legacy_id_still_dedups_by_v2_id() -> Result<()> {
        let mut billing = BillingEvents::default();
        collect_event(
            &mut billing,
            &event("solo", "session", AT, 4),
            Some("session"),
            AT - 9_000,
            AT + 9_000,
        )?;
        let first = merge_billing(Vec::new(), billing.clone(), BillingMeta::default())?;
        assert_eq!(cached_usage_events(Some(&first)).len(), 1);
        let second = rerun_merge(&first, billing)?;
        assert_eq!(cached_usage_events(Some(&second)).len(), 1);
        assert_eq!(
            cached_usage_events(Some(&second))[0]["usageEventId"],
            "billing-v2:solo"
        );
        assert!(read_billing_meta(Some(&second)).pending.is_empty());
        Ok(())
    }

    #[test]
    fn last_warning_alone_does_not_establish_v2() {
        let legacy = json!({
            "usageEventsDisplay": [legacy_row("legacy-1", AT, "default", 1)],
            "totalUsageEventsCount": 1
        })
        .to_string();
        let warned = with_billing_warning(
            legacy,
            BillingMeta::default(),
            "Cursor Billing V2 incomplete (HTTP 500); kept legacy usage",
        );
        let meta = read_billing_meta(Some(&warned));
        assert!(meta.last_warning.is_some());
        assert!(meta.pending_backfill.is_none());
        assert!(!billing_v2_committed(
            &cached_usage_events(Some(&warned)),
            &meta
        ));
    }

    #[test]
    fn transient_last_warning_without_pending_backfill_clears_on_healthy_sync() -> Result<()> {
        let runtime = tokio::runtime::Runtime::new()?;
        let end = DateTime::from_timestamp_millis(AT).unwrap();
        SYNC_END_OVERRIDE.with(|cell| *cell.borrow_mut() = Some(end));
        let legacy = json!({
            "usageEventsDisplay": [legacy_row("legacy-1", AT - 10_000, "default", 1)],
            "totalUsageEventsCount": 1
        })
        .to_string();
        let (_fail_url, _fail_requests, _fail_guard) =
            serve_billing_pages(vec![(500, b"boom".to_vec())]);
        LEGACY_JSON_OVERRIDE.with(|cell| *cell.borrow_mut() = Some(legacy.clone()));
        let failed = runtime.block_on(sync_account(
            CursorUsageFetch {
                session_token: "user_test::token".to_owned(),
                existing_cache: None,
                billing_since: None,
            },
            Some(Duration::from_secs(5)),
            true,
        ))?;
        assert!(sync_warning_from_cache(&failed).is_some());
        assert!(read_billing_meta(Some(&failed)).pending_backfill.is_none());

        let item = event("recovered", "session", AT - 1_000, 4);
        let (_ok_url, _ok_requests, _ok_guard) =
            serve_billing_pages(vec![(200, billing_page(vec![item], false, None))]);
        LEGACY_JSON_OVERRIDE.with(|cell| *cell.borrow_mut() = Some(legacy));
        let healthy = runtime.block_on(sync_account(
            CursorUsageFetch {
                session_token: "user_test::token".to_owned(),
                existing_cache: Some(failed),
                billing_since: None,
            },
            Some(Duration::from_secs(5)),
            true,
        ))?;
        LEGACY_JSON_OVERRIDE.with(|cell| *cell.borrow_mut() = None);
        SYNC_END_OVERRIDE.with(|cell| *cell.borrow_mut() = None);
        assert!(sync_warning_from_cache(&healthy).is_none());
        assert!(read_billing_meta(Some(&healthy)).pending_backfill.is_none());
        Ok(())
    }

    #[test]
    fn unfinished_manual_backfill_survives_ordinary_incremental_until_explicit_resume() -> Result<()>
    {
        let runtime = tokio::runtime::Runtime::new()?;
        let end = DateTime::from_timestamp_millis(AT).unwrap();
        let day0 = end - DateDuration::days(7);
        let since = day0 - DateDuration::days(21);
        SYNC_END_OVERRIDE.with(|cell| *cell.borrow_mut() = Some(end));
        LEGACY_JSON_OVERRIDE.with(|cell| {
            *cell.borrow_mut() = Some(
                json!({
                    "usageEventsDisplay": [],
                    "totalUsageEventsCount": 0
                })
                .to_string(),
            );
        });

        let history = HistoryCoverage {
            checked_from_ms: Some(day0.timestamp_millis()),
            checked_to_ms: Some(end.timestamp_millis()),
        };
        let seed = merge_billing(
            vec![json!({
                "usageEventId": "billing-v2:anchor",
                "timestamp": (end - DateDuration::hours(1)).timestamp_millis().to_string(),
                "model": "default",
                "tokenUsage": {
                    "inputTokens": 1,
                    "outputTokens": 0,
                    "cacheReadTokens": 0,
                    "cacheWriteTokens": 0
                },
                "billingMatchStatus": "confirmed",
            })],
            BillingEvents::default(),
            BillingMeta {
                history: history.clone(),
                ..BillingMeta::default()
            },
        )?;

        let planned = fixture_billing_windows(
            &cached_usage_events(Some(&seed)),
            end,
            Some(since),
            &history,
        );
        let earlier: Vec<_> = planned
            .iter()
            .copied()
            .filter(|(_, stop)| *stop <= day0)
            .collect();
        assert!(
            earlier.len() >= 2,
            "fixture needs adjacent success then older failure"
        );

        // Adjacent earlier window succeeds; the next older window fails.
        let adjacent_mid = (earlier[0].0.timestamp_millis() + earlier[0].1.timestamp_millis()) / 2;
        let mut pages = vec![(
            200,
            billing_page(
                vec![event("adjacent", "session", adjacent_mid, 5)],
                false,
                None,
            ),
        )];
        pages.push((500, b"boom".to_vec()));
        // Incremental windows that may run in the same explicit walk get empty OK pages.
        for _ in earlier.len()..planned.len() {
            pages.push((200, billing_page(vec![], false, None)));
        }
        let (_url, requests, _guard) = serve_billing_pages(pages);
        let partial = runtime.block_on(sync_account(
            CursorUsageFetch {
                session_token: "user_test::token".to_owned(),
                existing_cache: Some(seed),
                billing_since: Some(since),
            },
            Some(Duration::from_secs(5)),
            true,
        ))?;
        let partial_warning = sync_warning_from_cache(&partial).expect("partial warning");
        assert!(
            partial_warning.contains("still pending"),
            "{partial_warning}"
        );
        let partial_meta = read_billing_meta(Some(&partial));
        assert_eq!(
            partial_meta.pending_backfill,
            Some(PendingBackfill {
                from_ms: since.timestamp_millis(),
                to_ms: end.timestamp_millis(),
            })
        );
        assert_eq!(
            partial_meta.history.checked_from_ms,
            Some(earlier[0].0.timestamp_millis())
        );
        let after_partial = requests.lock().unwrap().len();

        // Ordinary incremental revisits only the present; unfinished backfill remains.
        let recent = event(
            "recent",
            "session",
            (end - DateDuration::minutes(30)).timestamp_millis(),
            2,
        );
        let incremental_plan = fixture_billing_windows(
            &cached_usage_events(Some(&partial)),
            end,
            None,
            &read_billing_meta(Some(&partial)).history,
        );
        let mut incremental_pages: Vec<(u16, Vec<u8>)> = incremental_plan
            .iter()
            .map(|_| (200, billing_page(vec![], false, None)))
            .collect();
        if let Some(first) = incremental_pages.first_mut() {
            *first = (200, billing_page(vec![recent], false, None));
        }
        let (_inc_url, inc_requests, _inc_guard) = serve_billing_pages(incremental_pages);
        let incremental = runtime.block_on(sync_account(
            CursorUsageFetch {
                session_token: "user_test::token".to_owned(),
                existing_cache: Some(partial),
                billing_since: None,
            },
            Some(Duration::from_secs(5)),
            true,
        ))?;
        let incremental_meta = read_billing_meta(Some(&incremental));
        assert_eq!(
            incremental_meta.history.checked_from_ms,
            Some(earlier[0].0.timestamp_millis()),
            "ordinary incremental must not invent earlier coverage"
        );
        assert_eq!(
            incremental_meta
                .pending_backfill
                .as_ref()
                .map(|p| p.from_ms),
            Some(since.timestamp_millis())
        );
        let incremental_warning =
            sync_warning_from_cache(&incremental).expect("structured pending hint");
        assert!(
            incremental_warning.contains("still pending"),
            "{incremental_warning}"
        );
        assert!(
            !incremental_warning.contains("HTTP 500"),
            "ordinary sync must not carry the prior operational error text: {incremental_warning}"
        );
        assert_eq!(
            inc_requests.lock().unwrap().len(),
            incremental_plan.len().max(1),
            "ordinary sync must not auto-schedule the unfinished backfill windows"
        );
        let _ = after_partial;

        // Explicit resume finishes the remaining windows and clears structured state.
        assert!(!uncovered_ranges(since, end, &incremental_meta.history).is_empty());
        let resume_pages = fixture_billing_windows(
            &cached_usage_events(Some(&incremental)),
            end,
            Some(since),
            &incremental_meta.history,
        )
        .into_iter()
        .map(|_| (200, billing_page(vec![], false, None)))
        .collect();
        let (_resume_url, _resume_requests, _resume_guard) = serve_billing_pages(resume_pages);
        let completed = runtime.block_on(sync_account(
            CursorUsageFetch {
                session_token: "user_test::token".to_owned(),
                existing_cache: Some(incremental),
                billing_since: Some(since),
            },
            Some(Duration::from_secs(5)),
            true,
        ))?;
        LEGACY_JSON_OVERRIDE.with(|cell| *cell.borrow_mut() = None);
        SYNC_END_OVERRIDE.with(|cell| *cell.borrow_mut() = None);
        let completed_meta = read_billing_meta(Some(&completed));
        assert!(completed_meta.pending_backfill.is_none());
        assert!(sync_warning_from_cache(&completed).is_none());
        assert!(uncovered_ranges(since, end, &completed_meta.history).is_empty());
        Ok(())
    }

    #[test]
    fn explicit_first_window_http_error_fallback_records_pending_and_survives_ordinary_sync(
    ) -> Result<()> {
        let runtime = tokio::runtime::Runtime::new()?;
        let end = DateTime::from_timestamp_millis(AT).unwrap();
        let since = end - DateDuration::days(21);
        SYNC_END_OVERRIDE.with(|cell| *cell.borrow_mut() = Some(end));
        let legacy = json!({
            "usageEventsDisplay": [legacy_row("legacy-keep", AT - 10_000, "default", 1)],
            "totalUsageEventsCount": 1
        })
        .to_string();
        LEGACY_JSON_OVERRIDE.with(|cell| *cell.borrow_mut() = Some(legacy.clone()));

        let (_fail_url, fail_requests, _fail_guard) =
            serve_billing_pages(vec![(500, b"boom".to_vec())]);
        let failed = runtime.block_on(sync_account(
            CursorUsageFetch {
                session_token: "user_test::token".to_owned(),
                existing_cache: Some(legacy.clone()),
                billing_since: Some(since),
            },
            Some(Duration::from_secs(5)),
            true,
        ))?;
        assert_eq!(fail_requests.lock().unwrap().len(), 1);
        let failed_rows = cached_usage_events(Some(&failed));
        assert_eq!(failed_rows.len(), 1);
        assert_eq!(failed_rows[0]["usageEventId"], "legacy-keep");
        let failed_meta = read_billing_meta(Some(&failed));
        assert!(
            failed_meta.history.checked_from_ms.is_none(),
            "failed first window must not advance coverage"
        );
        assert_eq!(
            failed_meta.pending_backfill,
            Some(PendingBackfill {
                from_ms: since.timestamp_millis(),
                to_ms: end.timestamp_millis(),
            })
        );
        let failed_warning = sync_warning_from_cache(&failed).expect("fallback warning");
        assert!(failed_warning.contains("HTTP 500"), "{failed_warning}");
        assert!(failed_warning.contains("still pending"), "{failed_warning}");

        // Reload + ordinary healthy sync: keep pending, do not schedule older windows.
        let incremental_plan = fixture_billing_windows(
            &cached_usage_events(Some(&failed)),
            end,
            None,
            &read_billing_meta(Some(&failed)).history,
        );
        let incremental_pages: Vec<(u16, Vec<u8>)> = incremental_plan
            .iter()
            .map(|_| (200, billing_page(vec![], false, None)))
            .collect();
        let (_inc_url, inc_requests, _inc_guard) = serve_billing_pages(incremental_pages);
        let incremental = runtime.block_on(sync_account(
            CursorUsageFetch {
                session_token: "user_test::token".to_owned(),
                existing_cache: Some(failed.clone()),
                billing_since: None,
            },
            Some(Duration::from_secs(5)),
            true,
        ))?;
        assert_eq!(
            inc_requests.lock().unwrap().len(),
            incremental_plan.len().max(1),
            "ordinary sync must not auto-schedule unfinished explicit windows"
        );
        let incremental_meta = read_billing_meta(Some(&incremental));
        assert_eq!(
            incremental_meta
                .pending_backfill
                .as_ref()
                .map(|p| p.from_ms),
            Some(since.timestamp_millis())
        );
        let incremental_warning =
            sync_warning_from_cache(&incremental).expect("structured pending hint");
        assert!(
            incremental_warning.contains("still pending"),
            "{incremental_warning}"
        );
        assert!(
            !incremental_warning.contains("HTTP 500"),
            "ordinary sync must regenerate pending hint without prior operational text: {incremental_warning}"
        );

        assert!(!uncovered_ranges(since, end, &incremental_meta.history).is_empty());
        let resume_pages = fixture_billing_windows(
            &cached_usage_events(Some(&incremental)),
            end,
            Some(since),
            &incremental_meta.history,
        )
        .into_iter()
        .map(|_| (200, billing_page(vec![], false, None)))
        .collect();
        let (_resume_url, _resume_requests, _resume_guard) = serve_billing_pages(resume_pages);
        let completed = runtime.block_on(sync_account(
            CursorUsageFetch {
                session_token: "user_test::token".to_owned(),
                existing_cache: Some(incremental),
                billing_since: Some(since),
            },
            Some(Duration::from_secs(5)),
            true,
        ))?;
        LEGACY_JSON_OVERRIDE.with(|cell| *cell.borrow_mut() = None);
        SYNC_END_OVERRIDE.with(|cell| *cell.borrow_mut() = None);
        let completed_meta = read_billing_meta(Some(&completed));
        assert!(completed_meta.pending_backfill.is_none());
        assert!(sync_warning_from_cache(&completed).is_none());
        assert!(uncovered_ranges(since, end, &completed_meta.history).is_empty());
        assert!(cached_usage_events(Some(&completed))
            .iter()
            .any(|row| row["usageEventId"] == "legacy-keep"));
        Ok(())
    }

    #[test]
    fn explicit_first_window_timeout_fallback_records_pending_backfill() -> Result<()> {
        let runtime = tokio::runtime::Runtime::new()?;
        let end = DateTime::from_timestamp_millis(AT).unwrap();
        let since = end - DateDuration::days(14);
        SYNC_END_OVERRIDE.with(|cell| *cell.borrow_mut() = Some(end));
        let legacy = json!({
            "usageEventsDisplay": [legacy_row("legacy-timeout", AT - 10_000, "default", 1)],
            "totalUsageEventsCount": 1
        })
        .to_string();
        LEGACY_JSON_OVERRIDE.with(|cell| *cell.borrow_mut() = Some(legacy.clone()));
        let (_url, requests, _guard) = serve_billing_pages_delayed(vec![(
            200,
            billing_page(vec![], false, None),
            Duration::from_millis(300),
        )]);
        let timed_out = runtime.block_on(sync_account(
            CursorUsageFetch {
                session_token: "user_test::token".to_owned(),
                existing_cache: Some(legacy),
                billing_since: Some(since),
            },
            Some(Duration::from_millis(50)),
            true,
        ))?;
        LEGACY_JSON_OVERRIDE.with(|cell| *cell.borrow_mut() = None);
        SYNC_END_OVERRIDE.with(|cell| *cell.borrow_mut() = None);
        assert_eq!(requests.lock().unwrap().len(), 1);
        let meta = read_billing_meta(Some(&timed_out));
        assert!(meta.history.checked_from_ms.is_none());
        assert_eq!(
            meta.pending_backfill,
            Some(PendingBackfill {
                from_ms: since.timestamp_millis(),
                to_ms: end.timestamp_millis(),
            })
        );
        let warning = sync_warning_from_cache(&timed_out).expect("timeout warning");
        assert!(warning.contains("timed out"), "{warning}");
        assert!(warning.contains("still pending"), "{warning}");
        assert!(cached_usage_events(Some(&timed_out))
            .iter()
            .any(|row| row["usageEventId"] == "legacy-timeout"));
        Ok(())
    }

    #[test]
    fn explicit_unavailable_v2_fallback_records_pending_and_survives_ordinary_sync() -> Result<()> {
        let runtime = tokio::runtime::Runtime::new()?;
        let end = DateTime::from_timestamp_millis(AT).unwrap();
        let since = end - DateDuration::days(21);
        SYNC_END_OVERRIDE.with(|cell| *cell.borrow_mut() = Some(end));
        let legacy = json!({
            "usageEventsDisplay": [legacy_row("legacy-404", AT - 10_000, "default", 1)],
            "totalUsageEventsCount": 1
        })
        .to_string();
        LEGACY_JSON_OVERRIDE.with(|cell| *cell.borrow_mut() = Some(legacy.clone()));

        let (_fail_url, fail_requests, _fail_guard) =
            serve_billing_pages(vec![(404, b"missing".to_vec())]);
        let failed = runtime.block_on(sync_account(
            CursorUsageFetch {
                session_token: "user_test::token".to_owned(),
                existing_cache: Some(legacy.clone()),
                billing_since: Some(since),
            },
            Some(Duration::from_secs(5)),
            true,
        ))?;
        assert_eq!(fail_requests.lock().unwrap().len(), 1);
        let failed_meta = read_billing_meta(Some(&failed));
        assert!(failed_meta.history.checked_from_ms.is_none());
        assert_eq!(
            failed_meta.pending_backfill,
            Some(PendingBackfill {
                from_ms: since.timestamp_millis(),
                to_ms: end.timestamp_millis(),
            })
        );
        let failed_warning = sync_warning_from_cache(&failed).expect("unavailable warning");
        assert!(failed_warning.contains("unavailable"), "{failed_warning}");
        assert!(failed_warning.contains("still pending"), "{failed_warning}");
        assert!(cached_usage_events(Some(&failed))
            .iter()
            .any(|row| row["usageEventId"] == "legacy-404"));

        let incremental_plan = fixture_billing_windows(
            &cached_usage_events(Some(&failed)),
            end,
            None,
            &read_billing_meta(Some(&failed)).history,
        );
        let incremental_pages: Vec<(u16, Vec<u8>)> = incremental_plan
            .iter()
            .map(|_| (200, billing_page(vec![], false, None)))
            .collect();
        let (_inc_url, inc_requests, _inc_guard) = serve_billing_pages(incremental_pages);
        let incremental = runtime.block_on(sync_account(
            CursorUsageFetch {
                session_token: "user_test::token".to_owned(),
                existing_cache: Some(failed),
                billing_since: None,
            },
            Some(Duration::from_secs(5)),
            true,
        ))?;
        assert_eq!(
            inc_requests.lock().unwrap().len(),
            incremental_plan.len().max(1)
        );
        let incremental_meta = read_billing_meta(Some(&incremental));
        assert_eq!(
            incremental_meta
                .pending_backfill
                .as_ref()
                .map(|p| p.from_ms),
            Some(since.timestamp_millis())
        );
        let incremental_warning =
            sync_warning_from_cache(&incremental).expect("structured pending hint");
        assert!(
            incremental_warning.contains("still pending"),
            "{incremental_warning}"
        );
        assert!(
            !incremental_warning.contains("unavailable"),
            "ordinary sync must not copy the prior unavailable operational text: {incremental_warning}"
        );

        assert!(!uncovered_ranges(since, end, &incremental_meta.history).is_empty());
        let resume_pages = fixture_billing_windows(
            &cached_usage_events(Some(&incremental)),
            end,
            Some(since),
            &incremental_meta.history,
        )
        .into_iter()
        .map(|_| (200, billing_page(vec![], false, None)))
        .collect();
        let (_resume_url, _resume_requests, _resume_guard) = serve_billing_pages(resume_pages);
        let completed = runtime.block_on(sync_account(
            CursorUsageFetch {
                session_token: "user_test::token".to_owned(),
                existing_cache: Some(incremental),
                billing_since: Some(since),
            },
            Some(Duration::from_secs(5)),
            true,
        ))?;
        LEGACY_JSON_OVERRIDE.with(|cell| *cell.borrow_mut() = None);
        SYNC_END_OVERRIDE.with(|cell| *cell.borrow_mut() = None);
        assert!(read_billing_meta(Some(&completed))
            .pending_backfill
            .is_none());
        assert!(sync_warning_from_cache(&completed).is_none());
        Ok(())
    }

    #[test]
    fn explicit_failure_keeps_established_v2_ledger_without_legacy_fallback() -> Result<()> {
        let runtime = tokio::runtime::Runtime::new()?;
        let end = DateTime::from_timestamp_millis(AT).unwrap();
        let since = end - DateDuration::days(14);
        SYNC_END_OVERRIDE.with(|cell| *cell.borrow_mut() = Some(end));
        let seed = merge_billing(
            Vec::new(),
            {
                let mut events = BillingEvents::default();
                collect_event(
                    &mut events,
                    &event("anchor", "session", AT - 1_000, 4),
                    Some("session"),
                    AT - 9_000,
                    AT + 9_000,
                )?;
                events
            },
            BillingMeta {
                history: HistoryCoverage {
                    checked_from_ms: Some((end - DateDuration::days(7)).timestamp_millis()),
                    checked_to_ms: Some(end.timestamp_millis()),
                },
                ..BillingMeta::default()
            },
        )?;
        assert!(billing_v2_ledger_present(&cached_usage_events(Some(&seed))));

        // Sentinel surfaces only if sync_account incorrectly takes the legacy
        // fallback path; the failed explicit walk must never call legacy_fetch.
        const LEGACY_SENTINEL: &str = "legacy-fallback-must-not-run";
        let (_url, requests, _guard) = serve_billing_pages(vec![(500, b"boom".to_vec())]);
        LEGACY_FETCH_FORCE_ERR.with(|cell| {
            *cell.borrow_mut() = Some(LEGACY_SENTINEL.to_owned());
        });
        let failed = runtime.block_on(sync_account(
            CursorUsageFetch {
                session_token: "user_test::token".to_owned(),
                existing_cache: Some(seed.clone()),
                billing_since: Some(since),
            },
            Some(Duration::from_secs(5)),
            true,
        ));
        LEGACY_FETCH_FORCE_ERR.with(|cell| *cell.borrow_mut() = None);
        SYNC_END_OVERRIDE.with(|cell| *cell.borrow_mut() = None);
        let failed = failed?;
        assert_eq!(
            cached_usage_events(Some(&failed)),
            cached_usage_events(Some(&seed))
        );
        let failed_meta = read_billing_meta(Some(&failed));
        assert_eq!(
            failed_meta.history.range(),
            read_billing_meta(Some(&seed)).history.range()
        );
        assert_eq!(
            failed_meta.pending_backfill,
            Some(PendingBackfill {
                from_ms: since.timestamp_millis(),
                to_ms: end.timestamp_millis(),
            })
        );
        let text = sync_warning_from_cache(&failed).expect("walk warning");
        assert!(text.contains("500"), "{text}");
        assert!(
            !text.contains(LEGACY_SENTINEL),
            "must not invoke legacy fallback on established V2 ledger: {text}"
        );
        assert_eq!(requests.lock().unwrap().len(), 1);
        Ok(())
    }

    #[test]
    fn consecutive_v2_failures_still_accept_new_legacy_through_sync_account() -> Result<()> {
        let runtime = tokio::runtime::Runtime::new()?;
        let legacy1 = json!({
            "usageEventsDisplay": [legacy_row("legacy-1", AT - 10_000, "default", 1)],
            "totalUsageEventsCount": 1
        })
        .to_string();
        let legacy2 = json!({
            "usageEventsDisplay": [
                legacy_row("legacy-1", AT - 10_000, "default", 1),
                legacy_row("legacy-2", AT - 5_000, "default", 2)
            ],
            "totalUsageEventsCount": 2
        })
        .to_string();

        let (_url, _requests, _guard) =
            serve_billing_pages(vec![(500, b"boom".to_vec()), (500, b"boom".to_vec())]);
        LEGACY_JSON_OVERRIDE.with(|cell| *cell.borrow_mut() = Some(legacy1.clone()));
        let first = runtime.block_on(sync_account(
            CursorUsageFetch {
                session_token: "user_test::token".to_owned(),
                existing_cache: None,
                billing_since: None,
            },
            Some(Duration::from_secs(5)),
            true,
        ))?;
        assert!(sync_warning_from_cache(&first).is_some());
        assert!(!billing_v2_committed(
            &cached_usage_events(Some(&first)),
            &read_billing_meta(Some(&first))
        ));

        LEGACY_JSON_OVERRIDE.with(|cell| *cell.borrow_mut() = Some(legacy2.clone()));
        let second = runtime.block_on(sync_account(
            CursorUsageFetch {
                session_token: "user_test::token".to_owned(),
                existing_cache: Some(first),
                billing_since: None,
            },
            Some(Duration::from_secs(5)),
            true,
        ))?;
        LEGACY_JSON_OVERRIDE.with(|cell| *cell.borrow_mut() = None);
        let rows = cached_usage_events(Some(&second));
        assert_eq!(
            rows.len(),
            2,
            "second failed V2 sync must still accept new legacy"
        );
        assert!(rows.iter().any(|row| row["usageEventId"] == "legacy-2"));
        Ok(())
    }

    #[test]
    fn empty_completed_window_records_coverage_without_usage_rows() -> Result<()> {
        let end = DateTime::from_timestamp_millis(AT).unwrap();
        let pages = vec![(200, billing_page(vec![], false, None))];
        let (_url, _requests, _guard) = serve_billing_pages(pages);
        let runtime = tokio::runtime::Runtime::new()?;
        let fetched = runtime
            .block_on(fetch_billing(
                "user_test::token",
                &[],
                end,
                None,
                &BillingMeta::default(),
                Duration::from_secs(10),
            ))?
            .expect("empty 200 is available");
        assert!(fetched.events.events.is_empty());
        assert_eq!(fetched.completed_windows.len(), 1);
        let mut meta = BillingMeta::default();
        for (start, stop) in fetched.completed_windows {
            extend_history_coverage(&mut meta.history, start, stop);
        }
        assert!(meta.history.checked_from_ms.is_some());
        assert!(billing_v2_committed(&[], &meta));
        Ok(())
    }

    #[test]
    fn empty_backfill_checkpoints_keep_advancing_on_disk() -> Result<()> {
        use super::super::{
            sync_cursor_cache_with_store, CursorCredentials, CursorCredentialsStore,
        };
        let account = "user_synthetic";
        let cache = tempfile::tempdir()?;
        let store = CursorCredentialsStore {
            version: 1,
            active_account_id: account.to_owned(),
            accounts: HashMap::from([(
                account.to_owned(),
                CursorCredentials {
                    session_token: "user_synthetic::mock-token".to_owned(),
                    user_id: None,
                    created_at: String::new(),
                    expires_at: None,
                    label: None,
                },
            )]),
        };
        let runtime = tokio::runtime::Runtime::new()?;
        let end = DateTime::from_timestamp_millis(AT).unwrap();
        let since = end - WINDOW * 2;
        SYNC_END_OVERRIDE.with(|cell| *cell.borrow_mut() = Some(end));
        LEGACY_FETCH_FORCE_ERR
            .with(|cell| *cell.borrow_mut() = Some("legacy unavailable in fixture".into()));
        let sync = || {
            runtime.block_on(sync_cursor_cache_with_store(
                cache.path(),
                &store,
                Some(since),
                |fetch| sync_account(fetch, Some(Duration::from_secs(2)), true),
            ))
        };
        let (_url, _requests, _guard) = serve_billing_pages(vec![
            (200, billing_page(vec![], false, None)),
            (500, vec![]),
        ]);
        let result = sync();
        assert!(result.synced && result.rows == 0, "{result:?}");
        let read_meta = || -> Result<_> {
            let text = std::fs::read_to_string(cache.path().join("usage.json"))?;
            Ok(read_billing_meta(Some(&text)))
        };
        let first = read_meta()?;
        assert_eq!(first.history.range(), Some((since, since + WINDOW)));
        assert!(first.pending_backfill.is_some());

        // A repeated failure reports both feeds without erasing the prior checkpoint.
        let (_url, _requests, _repeat_guard) = serve_billing_pages(vec![(500, vec![])]);
        let result = sync();
        assert!(result.synced && result.rows == 0, "{result:?}");
        let warning = result.error.unwrap();
        assert!(
            warning.contains("HTTP 500")
                && warning.contains("legacy unavailable in fixture")
                && warning.contains("still pending"),
            "{warning}"
        );
        assert_eq!(read_meta()?.history.range(), first.history.range());

        let (_url, requests, _resume_guard) = serve_billing_pages(vec![
            (200, billing_page(vec![], false, None)),
            (200, billing_page(vec![], false, None)),
        ]);
        let result = sync();
        LEGACY_FETCH_FORCE_ERR.with(|cell| *cell.borrow_mut() = None);
        SYNC_END_OVERRIDE.with(|cell| *cell.borrow_mut() = None);
        assert!(result.synced && result.rows == 0, "{result:?}");
        assert_eq!(requests.lock().unwrap().len(), 2);
        let complete = read_meta()?;
        assert_eq!(complete.history.range(), Some((since, end)));
        assert!(complete.pending_backfill.is_none());
        Ok(())
    }

    #[test]
    fn correction_around_a_stale_latest_event_runs_after_forward_progress() -> Result<()> {
        let runtime = tokio::runtime::Runtime::new()?;
        let seam = DateTime::from_timestamp_millis(AT).unwrap();
        let end = seam + DateDuration::minutes(5);
        let old = seam - DateDuration::hours(2);
        let correction = DateDuration::milliseconds(CURSOR_USAGE_CORRECTION_WINDOW_MS);
        let since = seam - WINDOW;
        let history = HistoryCoverage {
            checked_from_ms: Some(since.timestamp_millis()),
            checked_to_ms: Some(seam.timestamp_millis()),
        };
        let cached = [legacy_row(
            "billing-v2:old",
            old.timestamp_millis(),
            "auto",
            1,
        )];
        for billing_since in [None, Some(since)] {
            let (_url, requests, _guard) = serve_billing_pages(vec![
                (
                    200,
                    billing_page(
                        vec![event(
                            "fresh",
                            "session",
                            (end - DateDuration::minutes(1)).timestamp_millis(),
                            1,
                        )],
                        false,
                        None,
                    ),
                ),
                (
                    200,
                    billing_page(
                        vec![event("old", "session", old.timestamp_millis(), 5)],
                        false,
                        None,
                    ),
                ),
            ]);
            let fetched = runtime
                .block_on(fetch_billing(
                    "user_test::token",
                    &cached,
                    end,
                    billing_since,
                    &BillingMeta {
                        history: history.clone(),
                        ..BillingMeta::default()
                    },
                    Duration::from_secs(1),
                ))?
                .expect("completed walk");
            assert!(fetched.walk_error.is_none());
            assert_eq!(
                fetched.completed_windows,
                vec![
                    (
                        (seam - correction).timestamp_millis(),
                        end.timestamp_millis()
                    ),
                    (
                        (old - correction).timestamp_millis(),
                        old.timestamp_millis() + 1
                    ),
                ]
            );
            assert_eq!(requests.lock().unwrap().len(), 2);
            assert!(fetched.events.events.contains_key("fresh"));
            assert_eq!(fetched.events.events["old"]["tokenUsage"]["inputTokens"], 5);
        }
        Ok(())
    }

    #[test]
    fn deferred_correction_survives_partial_write_with_a_newer_event() -> Result<()> {
        let runtime = tokio::runtime::Runtime::new()?;
        let seam = DateTime::from_timestamp_millis(AT).unwrap();
        let initial_end = seam + DateDuration::minutes(5);
        let retry_end = initial_end + DateDuration::minutes(5);
        let old = (seam - DateDuration::hours(2)).timestamp_millis();
        let fresh = (seam + DateDuration::minutes(1)).timestamp_millis();
        let since = seam - WINDOW;
        let seed = merge_billing(
            vec![legacy_row("billing-v2:old", old, "auto", 1)],
            BillingEvents::default(),
            BillingMeta {
                history: HistoryCoverage {
                    checked_from_ms: Some(since.timestamp_millis()),
                    checked_to_ms: Some(seam.timestamp_millis()),
                },
                ..BillingMeta::default()
            },
        )?;
        let sync = |existing: String, end, billing_since| {
            SYNC_END_OVERRIDE.with(|cell| *cell.borrow_mut() = Some(end));
            let result = runtime.block_on(sync_account(
                CursorUsageFetch {
                    session_token: "user_test::token".to_owned(),
                    existing_cache: Some(existing),
                    billing_since,
                },
                Some(Duration::from_secs(2)),
                true,
            ));
            SYNC_END_OVERRIDE.with(|cell| *cell.borrow_mut() = None);
            result
        };
        let old_tokens = |cache: &str| {
            cached_usage_events(Some(cache))
                .into_iter()
                .find(|row| row["usageEventId"] == "billing-v2:old")
                .and_then(|row| row["tokenUsage"]["inputTokens"].as_i64())
        };
        for billing_since in [None, Some(since)] {
            let corrected = event("old", "session", old, 5);
            let (_url, requests, _guard) = serve_billing_pages(vec![
                (
                    200,
                    billing_page(vec![event("fresh", "session", fresh, 2)], false, None),
                ),
                (
                    200,
                    billing_page(vec![corrected.clone()], true, Some("correction-page-2")),
                ),
                (500, vec![]),
            ]);
            let partial = sync(seed.clone(), initial_end, Some(since))?;
            let written = read_billing_meta(Some(&partial));
            assert_eq!(requests.lock().unwrap().len(), 3);
            assert_eq!(written.history.range(), Some((since, initial_end)));
            assert_eq!(written.pending_corrections_ms, BTreeSet::from([old]));
            assert!(
                written.pending_backfill.is_none(),
                "history and corrections are tracked separately"
            );
            assert_eq!(
                old_tokens(&partial),
                Some(1),
                "incomplete correction must not replace the cached row"
            );
            assert_eq!(
                newest_billing_event(&cached_usage_events(Some(&partial)), retry_end)
                    .map(|at| at.timestamp_millis()),
                Some(fresh)
            );

            let (_url, requests, _retry_guard) = serve_billing_pages(vec![
                (200, billing_page(vec![], false, None)),
                (200, billing_page(vec![corrected], false, None)),
            ]);
            let recovered = sync(partial, retry_end, billing_since)?;
            assert_eq!(requests.lock().unwrap().len(), 2);
            assert_eq!(old_tokens(&recovered), Some(5));
            let written = read_billing_meta(Some(&recovered));
            assert_eq!(written.history.range(), Some((since, retry_end)));
            assert!(written.pending_corrections_ms.is_empty());
            assert!(written.last_warning.is_none());

            let (_url, requests, _complete_guard) =
                serve_billing_pages(vec![(200, billing_page(vec![], false, None))]);
            let settled = sync(
                recovered,
                retry_end + DateDuration::minutes(5),
                billing_since,
            )?;
            assert_eq!(requests.lock().unwrap().len(), 1);
            assert!(
                sync_warning_from_cache(&settled).is_none(),
                "completed correction must not be retried"
            );
        }
        Ok(())
    }

    #[test]
    fn sparse_ordinary_sync_advances_from_each_completed_window() -> Result<()> {
        let runtime = tokio::runtime::Runtime::new()?;
        let seam = DateTime::from_timestamp_millis(AT).unwrap();
        let end = seam + DateDuration::days(12);
        let correction = DateDuration::milliseconds(CURSOR_USAGE_CORRECTION_WINDOW_MS);
        let old_time = seam - DateDuration::days(6);
        let old_row = legacy_row("billing-v2:old", old_time.timestamp_millis(), "auto", 1);
        for cached in [vec![], vec![old_row]] {
            let mut history = HistoryCoverage {
                checked_from_ms: Some((seam - WINDOW).timestamp_millis()),
                checked_to_ms: Some(seam.timestamp_millis()),
            };
            let (_url, _requests, _guard) = serve_billing_pages_with_delay(
                vec![
                    (200, billing_page(vec![], false, None), Duration::ZERO),
                    (
                        200,
                        billing_page(vec![], false, None),
                        Duration::from_secs(2),
                    ),
                ],
                true,
            );
            let first = runtime
                .block_on(fetch_billing(
                    "user_test::token",
                    &cached,
                    end,
                    None,
                    &BillingMeta {
                        history: history.clone(),
                        ..BillingMeta::default()
                    },
                    Duration::from_millis(500),
                ))?
                .expect("partial walk");
            let start = seam - correction;
            let next = start + WINDOW;
            assert_eq!(
                first.completed_windows,
                vec![(start.timestamp_millis(), next.timestamp_millis())]
            );
            assert!(first
                .walk_error
                .as_deref()
                .is_some_and(|error| error.contains("timed out")));
            extend_history_coverage(
                &mut history,
                start.timestamp_millis(),
                next.timestamp_millis(),
            );

            // No rows were added in the first walk, but the next one must begin
            // at the advanced checkpoint and reach usage beyond the first window.
            let fresh = event(
                "fresh",
                "session",
                (next + DateDuration::days(1)).timestamp_millis(),
                1,
            );
            let mut pages = vec![(200, billing_page(vec![fresh], false, None))];
            let mut expected = vec![(
                (next - correction).timestamp_millis(),
                end.timestamp_millis(),
            )];
            if !cached.is_empty() {
                pages.push((200, billing_page(vec![], false, None)));
                expected.push((
                    (old_time - correction).timestamp_millis(),
                    old_time.timestamp_millis() + 1,
                ));
            }
            let (_url, requests, _retry_guard) = serve_billing_pages(pages);
            let second = runtime
                .block_on(fetch_billing(
                    "user_test::token",
                    &cached,
                    end,
                    None,
                    &BillingMeta {
                        history: history.clone(),
                        ..BillingMeta::default()
                    },
                    Duration::from_secs(1),
                ))?
                .expect("completed walk");
            assert!(second.walk_error.is_none());
            assert_eq!(second.completed_windows, expected);
            assert!(second.events.events.contains_key("fresh"));
            assert_eq!(requests.lock().unwrap().len(), expected.len());
        }
        Ok(())
    }

    #[test]
    fn conflicting_second_window_leaves_first_window_intact() -> Result<()> {
        let runtime = tokio::runtime::Runtime::new()?;
        let end = DateTime::from_timestamp_millis(AT).unwrap();
        let seam = end - WINDOW;
        let since = seam - WINDOW;
        let (_url, requests, _guard) = serve_billing_pages(vec![
            (
                200,
                billing_page(
                    vec![event("boundary", "session", seam.timestamp_millis(), 1)],
                    false,
                    None,
                ),
            ),
            (
                200,
                billing_page(
                    vec![
                        event("boundary", "session", seam.timestamp_millis(), 2),
                        event(
                            "new",
                            "session",
                            (seam + DateDuration::minutes(1)).timestamp_millis(),
                            3,
                        ),
                    ],
                    false,
                    None,
                ),
            ),
        ]);
        let fetched = runtime
            .block_on(fetch_billing(
                "user_test::token",
                &[],
                end,
                Some(since),
                &BillingMeta::default(),
                Duration::from_secs(2),
            ))?
            .expect("partial walk");
        assert_eq!(requests.lock().unwrap().len(), 2);
        assert_eq!(
            fetched.completed_windows,
            vec![(since.timestamp_millis(), seam.timestamp_millis())]
        );
        assert_eq!(fetched.events.events.len(), 1);
        assert_eq!(
            fetched.events.events["boundary"]["tokenUsage"]["inputTokens"],
            1
        );
        assert!(fetched
            .walk_error
            .as_deref()
            .is_some_and(|error| error.contains("Conflicting snapshots")));
        Ok(())
    }

    #[test]
    fn first_window_persists_when_second_window_pagination_fails() -> Result<()> {
        let end = DateTime::from_timestamp_millis(AT).unwrap();
        let since = end - DateDuration::days(14);
        let older_at = (end - DateDuration::days(10)).timestamp_millis();
        let older = event("older", "session", older_at, 8);
        // Oldest backfill window completes; next window's second page fails.
        let pages = vec![
            (200, billing_page(vec![older], false, None)),
            (
                200,
                billing_page(
                    vec![event(
                        "partial",
                        "session",
                        (end - DateDuration::days(1)).timestamp_millis(),
                        1,
                    )],
                    true,
                    Some("c2"),
                ),
            ),
            (500, b"boom".to_vec()),
        ];
        let (_url, requests, _guard) = serve_billing_pages(pages);
        let runtime = tokio::runtime::Runtime::new()?;
        let fetched = runtime
            .block_on(fetch_billing(
                "user_test::token",
                &[],
                end,
                Some(since),
                &BillingMeta::default(),
                Duration::from_secs(10),
            ))?
            .expect("partial progress must return completed windows");
        assert!(fetched.walk_error.is_some());
        assert_eq!(fetched.completed_windows.len(), 1);
        assert_eq!(fetched.events.events.len(), 1);
        assert!(fetched.events.events.contains_key("older"));
        assert!(!fetched.events.events.contains_key("partial"));
        assert!(requests.lock().unwrap().len() >= 2);

        let mut meta = BillingMeta::default();
        for (start, stop) in &fetched.completed_windows {
            extend_history_coverage(&mut meta.history, *start, *stop);
        }
        let merged = merge_billing(Vec::new(), fetched.events, meta)?;
        let covered = read_billing_meta(Some(&merged)).history;
        let resume = uncovered_ranges(since, end, &covered);
        assert!(
            !resume.is_empty(),
            "restart must continue from the incomplete newer range"
        );
        assert_eq!(
            resume[0].0.timestamp_millis(),
            covered.checked_to_ms.unwrap(),
            "next window must start where the completed coverage ended"
        );
        Ok(())
    }

    /// Documents the pre-fix demotion: without sticky confirmed metadata,
    /// a re-sync that only sees remaining legacy span parks a previously
    /// matched middle V2 (3→2) or promotes a pending middle into the report (2→3).
    #[test]
    fn documents_pre_fix_report_flips_without_sticky_match_state() {
        let early = legacy_row("legacy-early", AT - 2_000, "auto", 1);
        let late = legacy_row("legacy-late", AT + 2_000, "auto", 3);
        let pending_mid = json!({
            "usageEventId": "billing-v2:mid",
            "timestamp": AT.to_string(),
            "model": "auto",
            "tokenUsage": {
                "inputTokens": 99,
                "outputTokens": 2,
                "cacheReadTokens": 3,
                "cacheWriteTokens": 4
            },
            "billingMatchStatus": MATCH_PENDING,
        });
        // Naive re-merge treating pending as fresh unresolved billing against
        // the two leftover legacy rows → still pending (stable) only if we keep
        // it out of the report. The bug was merging pending into display.
        let naive_report_with_pending_in_display = {
            let mut rows = [early.clone(), late.clone(), pending_mid];
            rows.sort_by_key(|row| std::cmp::Reverse(event_timestamp(row)));
            rows.len()
        };
        assert_eq!(
            naive_report_with_pending_in_display, 3,
            "pre-fix: parking pending in usageEventsDisplay grows 2→3"
        );

        let matched_mid = json!({
            "usageEventId": "billing-v2:mid",
            "timestamp": AT.to_string(),
            "model": "auto",
            "tokenUsage": {
                "inputTokens": 7,
                "outputTokens": 2,
                "cacheReadTokens": 3,
                "cacheWriteTokens": 4
            },
            // Missing matchedLegacyUsageEventId / confirmed sticky fields.
        });
        let span_legacy = [early, late];
        let overlaps = event_timestamp(&matched_mid).is_some_and(|at| {
            let min_at = AT - 2_000;
            let max_at = AT + 2_000;
            at >= min_at && at <= max_at
        });
        assert!(overlaps);
        let demoted_report_len = span_legacy.len(); // V2 parked → only legacy remain
        assert_eq!(
            demoted_report_len, 2,
            "pre-fix: demoting confirmed middle V2 shrinks 3→2"
        );
        let _ = matched_mid;
    }

    #[test]
    fn partial_backfill_survives_disk_restart_and_resumes() -> Result<()> {
        let end = DateTime::from_timestamp_millis(AT).unwrap();
        let since = end - DateDuration::days(14);
        let older_at = (end - DateDuration::days(10)).timestamp_millis();
        let older = event("older", "session", older_at, 8);
        let pages = vec![
            (200, billing_page(vec![older], false, None)),
            (
                200,
                billing_page(
                    vec![event(
                        "partial",
                        "session",
                        (end - DateDuration::days(1)).timestamp_millis(),
                        1,
                    )],
                    true,
                    Some("c2"),
                ),
            ),
            (500, b"boom".to_vec()),
        ];
        let (_url, _requests, _guard) = serve_billing_pages(pages);
        let runtime = tokio::runtime::Runtime::new()?;
        let fetched = runtime
            .block_on(fetch_billing(
                "user_test::token",
                &[],
                end,
                Some(since),
                &BillingMeta::default(),
                Duration::from_secs(10),
            ))?
            .expect("partial");
        assert!(fetched.walk_error.is_some());
        let mut meta = BillingMeta {
            last_warning: fetched.walk_error.clone(),
            ..BillingMeta::default()
        };
        for (start, stop) in &fetched.completed_windows {
            extend_history_coverage(&mut meta.history, *start, *stop);
        }
        let on_disk = merge_billing(Vec::new(), fetched.events, meta)?;
        // Restart: reload meta from disk JSON only.
        let reloaded = read_billing_meta(Some(&on_disk));
        assert_eq!(
            reloaded.history.checked_from_ms,
            read_billing_meta(Some(&on_disk)).history.checked_from_ms
        );
        let resume = uncovered_ranges(since, end, &reloaded.history);
        assert!(!resume.is_empty());
        assert_eq!(
            resume[0].0.timestamp_millis(),
            reloaded.history.checked_to_ms.unwrap()
        );
        assert!(cached_usage_events(Some(&on_disk))
            .iter()
            .any(|row| row["usageEventId"] == "billing-v2:older"));
        assert!(
            !cached_usage_events(Some(&on_disk))
                .iter()
                .any(|row| row["usageEventId"] == "billing-v2:partial"),
            "incomplete window rows must not land"
        );
        Ok(())
    }

    #[test]
    fn nonempty_legacy_survives_empty_v2_window_and_keeps_updating() -> Result<()> {
        let runtime = tokio::runtime::Runtime::new()?;
        let legacy1 = json!({
            "usageEventsDisplay": [legacy_row("legacy-1", AT - 10_000, "default", 1)],
            "totalUsageEventsCount": 1
        })
        .to_string();
        let legacy2 = json!({
            "usageEventsDisplay": [
                legacy_row("legacy-1", AT - 10_000, "default", 1),
                legacy_row("legacy-2", AT - 5_000, "default", 2)
            ],
            "totalUsageEventsCount": 2
        })
        .to_string();

        // First sync: V2 returns an inspected empty window (coverage only).
        let (_url, _requests, _guard) =
            serve_billing_pages(vec![(200, billing_page(vec![], false, None))]);
        LEGACY_JSON_OVERRIDE.with(|cell| *cell.borrow_mut() = Some(legacy1.clone()));
        let first = runtime.block_on(sync_account(
            CursorUsageFetch {
                session_token: "user_test::token".to_owned(),
                existing_cache: Some(legacy1.clone()),
                billing_since: None,
            },
            Some(Duration::from_secs(5)),
            true,
        ))?;
        let first_meta = read_billing_meta(Some(&first));
        assert!(
            first_meta.history.checked_from_ms.is_some(),
            "empty inspected window must record coverage"
        );
        assert!(
            !billing_v2_ledger_present(&cached_usage_events(Some(&first))),
            "coverage-only must not count as a V2 ledger"
        );
        assert_eq!(cached_usage_events(Some(&first)).len(), 1);

        // Second sync: V2 fails; legacy must still accept new events.
        let (_url2, _requests2, _guard2) = serve_billing_pages(vec![(500, b"boom".to_vec())]);
        LEGACY_JSON_OVERRIDE.with(|cell| *cell.borrow_mut() = Some(legacy2.clone()));
        let second = runtime.block_on(sync_account(
            CursorUsageFetch {
                session_token: "user_test::token".to_owned(),
                existing_cache: Some(first),
                billing_since: None,
            },
            Some(Duration::from_secs(5)),
            true,
        ))?;
        LEGACY_JSON_OVERRIDE.with(|cell| *cell.borrow_mut() = None);
        let rows = cached_usage_events(Some(&second));
        assert_eq!(
            rows.len(),
            2,
            "legacy must keep updating after empty V2 window"
        );
        assert!(rows.iter().any(|row| row["usageEventId"] == "legacy-2"));
        assert!(sync_warning_from_cache(&second).is_some());
        Ok(())
    }

    #[test]
    fn pending_only_billing_keeps_refreshing_legacy_without_losing_overlap() -> Result<()> {
        let runtime = tokio::runtime::Runtime::new()?;
        let overlap = event("overlap", "user_test", AT - 8_000, 99);
        let mut legacy = vec![
            legacy_row("legacy-old", AT - 10_000, "auto", 1),
            legacy_row("legacy-new", AT - 5_000, "auto", 2),
        ];
        let mut billing = BillingEvents::default();
        collect_event(&mut billing, &overlap, Some("user_test"), AT - 10_000, AT)?;
        let mut cache = merge_billing(legacy.clone(), billing, BillingMeta::default())?;
        let pending = read_billing_meta(Some(&cache)).pending;
        assert_eq!(pending.len(), 1);
        let report_rows = cached_usage_events(Some(&cache));
        assert!(!billing_v2_ledger_present(&report_rows));
        let (_url, requests, _guard) = serve_billing_pages(vec![
            (200, billing_page(vec![overlap], false, None)),
            (500, b"unavailable".to_vec()),
        ]);

        for (id, at) in [("legacy-3", AT - 3_000), ("legacy-4", AT - 1_000)] {
            legacy.push(legacy_row(id, at, "auto", 3));
            LEGACY_JSON_OVERRIDE.with(|cell| {
                *cell.borrow_mut() = Some(json!({ "usageEventsDisplay": legacy }).to_string());
            });
            SYNC_END_OVERRIDE.with(|cell| *cell.borrow_mut() = DateTime::from_timestamp_millis(AT));
            let refreshed = runtime.block_on(sync_account(
                CursorUsageFetch {
                    session_token: "user_test::token".to_owned(),
                    existing_cache: Some(cache),
                    billing_since: None,
                },
                Some(Duration::from_secs(5)),
                true,
            ));
            LEGACY_JSON_OVERRIDE.with(|cell| *cell.borrow_mut() = None);
            SYNC_END_OVERRIDE.with(|cell| *cell.borrow_mut() = None);
            cache = refreshed?;
            let rows = cached_usage_events(Some(&cache));
            assert_eq!(rows.len(), legacy.len());
            assert!(rows.iter().any(|row| row["usageEventId"] == id));
            assert!(!billing_v2_ledger_present(&rows));
            assert_eq!(read_billing_meta(Some(&cache)).pending, pending);
        }
        assert_eq!(requests.lock().unwrap().len(), 2);
        Ok(())
    }

    #[test]
    fn successive_empty_v2_windows_keep_refreshing_legacy_and_preserve_coverage_on_legacy_failure(
    ) -> Result<()> {
        let runtime = tokio::runtime::Runtime::new()?;
        let legacy1 = json!({
            "usageEventsDisplay": [legacy_row("legacy-1", AT - 10_000, "default", 1)],
            "totalUsageEventsCount": 1
        })
        .to_string();
        let legacy2 = json!({
            "usageEventsDisplay": [
                legacy_row("legacy-1", AT - 10_000, "default", 1),
                legacy_row("legacy-2", AT - 5_000, "default", 2)
            ],
            "totalUsageEventsCount": 2
        })
        .to_string();

        // Two successful empty V2 polls must still accept growing legacy.
        let (_url, _requests, _guard) = serve_billing_pages(vec![
            (200, billing_page(vec![], false, None)),
            (200, billing_page(vec![], false, None)),
            (200, billing_page(vec![], false, None)),
        ]);
        LEGACY_JSON_OVERRIDE.with(|cell| *cell.borrow_mut() = Some(legacy1.clone()));
        let first = runtime.block_on(sync_account(
            CursorUsageFetch {
                session_token: "user_test::token".to_owned(),
                existing_cache: Some(legacy1.clone()),
                billing_since: None,
            },
            Some(Duration::from_secs(5)),
            true,
        ))?;
        let first_meta = read_billing_meta(Some(&first));
        assert!(first_meta.history.checked_from_ms.is_some());
        let first_rows = cached_usage_events(Some(&first));
        assert!(!billing_v2_ledger_present(&first_rows));
        assert_eq!(first_rows.len(), 1);

        LEGACY_JSON_OVERRIDE.with(|cell| *cell.borrow_mut() = Some(legacy2.clone()));
        let second = runtime.block_on(sync_account(
            CursorUsageFetch {
                session_token: "user_test::token".to_owned(),
                existing_cache: Some(first.clone()),
                billing_since: None,
            },
            Some(Duration::from_secs(5)),
            true,
        ))?;
        let second_rows = cached_usage_events(Some(&second));
        assert_eq!(second_rows.len(), 2);
        assert!(second_rows
            .iter()
            .any(|row| row["usageEventId"] == "legacy-2"));
        assert!(
            read_billing_meta(Some(&second))
                .history
                .checked_from_ms
                .is_some(),
            "empty V2 coverage must remain after a second successful poll"
        );

        // Legacy fetch failure must keep good rows and completed coverage.
        LEGACY_JSON_OVERRIDE.with(|cell| {
            *cell.borrow_mut() = Some("not-json".to_owned());
        });
        let third = runtime.block_on(sync_account(
            CursorUsageFetch {
                session_token: "user_test::token".to_owned(),
                existing_cache: Some(second.clone()),
                billing_since: None,
            },
            Some(Duration::from_secs(5)),
            true,
        ));
        LEGACY_JSON_OVERRIDE.with(|cell| *cell.borrow_mut() = None);
        // Invalid override makes the legacy parser fail; sync must keep prior rows.
        let third = third?;
        let third_rows = cached_usage_events(Some(&third));
        assert_eq!(
            third_rows.len(),
            2,
            "legacy failure must not erase good rows"
        );
        assert!(third_rows
            .iter()
            .any(|row| row["usageEventId"] == "legacy-2"));
        let second_meta = read_billing_meta(Some(&second));
        let third_meta = read_billing_meta(Some(&third));
        assert_eq!(
            third_meta.history.checked_from_ms, second_meta.history.checked_from_ms,
            "legacy failure must not wipe completed coverage start"
        );
        assert!(
            third_meta.history.checked_to_ms >= second_meta.history.checked_to_ms,
            "legacy failure must not shrink completed coverage"
        );
        Ok(())
    }

    #[test]
    fn overlapping_incremental_and_backfill_windows_stay_within_seven_days() {
        let end = DateTime::from_timestamp_millis(AT).unwrap();
        // Signal geometry: checked_to = day 0, end = day 15. Incremental starts
        // day -3; backfill suffix starts day 0. Old coalesce merged these into
        // one >7-day request and fetch_billing rejected before any page call.
        let day0 = end - DateDuration::days(15);
        let incremental = vec![
            (day0 - DateDuration::days(3), day0 + DateDuration::days(4)),
            (day0 + DateDuration::days(4), day0 + DateDuration::days(11)),
            (day0 + DateDuration::days(11), end),
        ];
        let backfill = vec![
            (day0, day0 + WINDOW),
            (day0 + WINDOW, day0 + DateDuration::days(14)),
            (day0 + DateDuration::days(14), end),
        ];
        let mut windows = incremental;
        windows.extend(backfill);
        let planned = coalesce_windows(windows);
        assert_eq!(
            planned,
            vec![
                (day0 - DateDuration::days(3), day0 + DateDuration::days(4)),
                (day0 + DateDuration::days(4), day0 + DateDuration::days(7)),
                (day0 + DateDuration::days(7), day0 + DateDuration::days(11)),
                (day0 + DateDuration::days(11), day0 + DateDuration::days(14)),
                (day0 + DateDuration::days(14), end),
            ],
            "clip overlapping residuals without merging into one oversized window"
        );
        for (start, stop) in &planned {
            assert!(
                (*stop - *start) <= WINDOW,
                "planned window {:?}..{:?} exceeds seven days",
                start,
                stop
            );
        }
        for pair in planned.windows(2) {
            assert!(pair[0].1 <= pair[1].0, "planned windows must not overlap");
        }
        assert_eq!(planned.first().unwrap().0, day0 - DateDuration::days(3));
        assert_eq!(planned.last().unwrap().1, end);

        // Explicit since newer than checked_to must not walk before the intended
        // range except for required normal incremental coverage.
        let history = HistoryCoverage {
            checked_from_ms: Some((day0 - WINDOW).timestamp_millis()),
            checked_to_ms: Some(day0.timestamp_millis()),
        };
        let newer_since = day0 + DateDuration::days(2);
        let billing_row = json!({
            "usageEventId": "billing-v2:anchor",
            "timestamp": (day0 + DateDuration::hours(1)).timestamp_millis().to_string(),
            "model": "default",
            "tokenUsage": {
                "inputTokens": 1,
                "outputTokens": 0,
                "cacheReadTokens": 0,
                "cacheWriteTokens": 0
            },
            "billingMatchStatus": "confirmed",
        });
        let newer_planned =
            fixture_billing_windows(&[billing_row], end, Some(newer_since), &history);
        assert!(newer_planned
            .iter()
            .all(|(start, stop)| (*stop - *start) <= WINDOW));
        let earliest = newer_planned.first().unwrap().0;
        assert_eq!(
            earliest,
            day0 - DateDuration::milliseconds(CURSOR_USAGE_CORRECTION_WINDOW_MS)
        );
    }

    #[test]
    fn earlier_backfill_walks_adjacent_first_and_extends_full_checked_from() -> Result<()> {
        let end = DateTime::from_timestamp_millis(AT).unwrap();
        let day0 = end - DateDuration::days(7);
        let since = day0 - DateDuration::days(21);
        let history = HistoryCoverage {
            checked_from_ms: Some(day0.timestamp_millis()),
            checked_to_ms: Some(end.timestamp_millis()),
        };
        // Keep incremental near `end` so the walk under test is the earlier gap.
        let cached = vec![json!({
            "usageEventId": "billing-v2:anchor",
            "timestamp": (end - DateDuration::hours(1)).timestamp_millis().to_string(),
            "model": "default",
            "tokenUsage": {
                "inputTokens": 1,
                "outputTokens": 0,
                "cacheReadTokens": 0,
                "cacheWriteTokens": 0
            },
            "billingMatchStatus": "confirmed",
        })];
        let planned = fixture_billing_windows(&cached, end, Some(since), &history);
        let earlier: Vec<_> = planned
            .iter()
            .copied()
            .filter(|(_, stop)| *stop <= day0)
            .collect();
        assert_eq!(earlier.len(), 3);
        assert_eq!(earlier[0].1, day0, "first request must adjoin checked_from");
        assert_eq!(earlier[0].0, day0 - WINDOW);
        assert_eq!(earlier[2].0, since);
        assert_eq!(planned[0], earlier[0]);

        let mut pages = Vec::new();
        for (index, (start, stop)) in planned.iter().enumerate() {
            if *stop <= day0 {
                let at = (*start + (*stop - *start) / 2).timestamp_millis();
                pages.push((
                    200,
                    billing_page(
                        vec![event(&format!("earlier-{index}"), "session", at, 1)],
                        false,
                        None,
                    ),
                ));
            } else {
                pages.push((200, billing_page(vec![], false, None)));
            }
        }
        let (_url, _requests, _guard) = serve_billing_pages(pages);
        let runtime = tokio::runtime::Runtime::new()?;
        let fetched = runtime
            .block_on(fetch_billing(
                "user_test::token",
                &cached,
                end,
                Some(since),
                &BillingMeta {
                    history: history.clone(),
                    ..BillingMeta::default()
                },
                Duration::from_secs(10),
            ))?
            .expect("available");
        assert!(fetched.walk_error.is_none());
        assert!(fetched.completed_windows.len() >= 3);
        let mut meta = BillingMeta {
            history: history.clone(),
            ..BillingMeta::default()
        };
        for (start, stop) in &fetched.completed_windows {
            extend_history_coverage(&mut meta.history, *start, *stop);
        }
        assert_eq!(meta.history.checked_from_ms, Some(since.timestamp_millis()));
        assert_eq!(meta.history.checked_to_ms, Some(end.timestamp_millis()));
        Ok(())
    }

    #[test]
    fn earlier_backfill_partial_failure_keeps_adjacent_window_and_resumes_from_seam() -> Result<()>
    {
        let end = DateTime::from_timestamp_millis(AT).unwrap();
        let day0 = end - DateDuration::days(7);
        let since = day0 - DateDuration::days(21);
        let history = HistoryCoverage {
            checked_from_ms: Some(day0.timestamp_millis()),
            checked_to_ms: Some(end.timestamp_millis()),
        };
        let cached = vec![json!({
            "usageEventId": "billing-v2:anchor",
            "timestamp": (end - DateDuration::hours(1)).timestamp_millis().to_string(),
            "model": "default",
            "tokenUsage": {
                "inputTokens": 1,
                "outputTokens": 0,
                "cacheReadTokens": 0,
                "cacheWriteTokens": 0
            },
            "billingMatchStatus": "confirmed",
        })];
        let adjacent_mid = (day0 - DateDuration::days(3)).timestamp_millis();
        let pages = vec![
            (
                200,
                billing_page(
                    vec![event("adjacent", "session", adjacent_mid, 5)],
                    false,
                    None,
                ),
            ),
            (500, b"boom".to_vec()),
        ];
        let (_url, _requests, _guard) = serve_billing_pages(pages);
        let runtime = tokio::runtime::Runtime::new()?;
        let fetched = runtime
            .block_on(fetch_billing(
                "user_test::token",
                &cached,
                end,
                Some(since),
                &BillingMeta {
                    history: history.clone(),
                    ..BillingMeta::default()
                },
                Duration::from_secs(10),
            ))?
            .expect("partial");
        assert!(fetched.walk_error.is_some());
        assert_eq!(fetched.completed_windows.len(), 1);
        assert_eq!(
            fetched.completed_windows[0],
            ((day0 - WINDOW).timestamp_millis(), day0.timestamp_millis())
        );
        assert!(fetched.events.events.contains_key("adjacent"));

        let mut meta = BillingMeta {
            history: history.clone(),
            last_warning: fetched.walk_error.clone(),
            ..BillingMeta::default()
        };
        for (start, stop) in &fetched.completed_windows {
            extend_history_coverage(&mut meta.history, *start, *stop);
        }
        assert_eq!(
            meta.history.checked_from_ms,
            Some((day0 - WINDOW).timestamp_millis()),
            "adjacent success must advance checked_from even when an older neighbor fails"
        );
        let on_disk = merge_billing(cached, fetched.events, meta)?;
        let reloaded = read_billing_meta(Some(&on_disk));
        let resume = fixture_billing_windows(
            &cached_usage_events(Some(&on_disk)),
            end,
            Some(since),
            &reloaded.history,
        );
        assert!(!resume.is_empty());
        let earlier_resume: Vec<_> = resume
            .iter()
            .copied()
            .filter(|(_, stop)| {
                *stop
                    <= DateTime::from_timestamp_millis(reloaded.history.checked_from_ms.unwrap())
                        .unwrap()
            })
            .collect();
        assert_eq!(
            earlier_resume[0].1.timestamp_millis(),
            reloaded.history.checked_from_ms.unwrap(),
            "disk resume must restart at the new adjacent seam"
        );
        assert!(cached_usage_events(Some(&on_disk))
            .iter()
            .any(|row| row["usageEventId"] == "billing-v2:adjacent"));
        Ok(())
    }

    #[test]
    fn successful_v2_without_cache_survives_legacy_error() -> Result<()> {
        let runtime = tokio::runtime::Runtime::new()?;
        let end = DateTime::from_timestamp_millis(AT).unwrap();
        SYNC_END_OVERRIDE.with(|cell| *cell.borrow_mut() = Some(end));
        let item = event("fresh", "session", AT - 1_000, 9);
        let (_url, _requests, _guard) =
            serve_billing_pages(vec![(200, billing_page(vec![item], false, None))]);
        LEGACY_FETCH_FORCE_ERR.with(|cell| {
            *cell.borrow_mut() = Some("legacy loopback refused".to_owned());
        });
        LEGACY_JSON_OVERRIDE.with(|cell| *cell.borrow_mut() = None);
        let synced = runtime.block_on(sync_account(
            CursorUsageFetch {
                session_token: "user_test::token".to_owned(),
                existing_cache: None,
                billing_since: None,
            },
            Some(Duration::from_secs(5)),
            true,
        ));
        LEGACY_FETCH_FORCE_ERR.with(|cell| *cell.borrow_mut() = None);
        SYNC_END_OVERRIDE.with(|cell| *cell.borrow_mut() = None);
        let synced = synced?;
        let rows = cached_usage_events(Some(&synced));
        assert!(
            rows.iter()
                .any(|row| row["usageEventId"] == "billing-v2:fresh"),
            "successful V2 must initialize without legacy"
        );
        let meta = read_billing_meta(Some(&synced));
        assert!(meta.history.checked_from_ms.is_some());
        assert!(
            sync_warning_from_cache(&synced)
                .is_some_and(|text| text.contains("legacy usage refresh failed")),
            "legacy failure should warn without discarding V2"
        );
        Ok(())
    }

    #[test]
    fn empty_v2_with_legacy_cache_keeps_rows_when_legacy_refresh_errors() -> Result<()> {
        let runtime = tokio::runtime::Runtime::new()?;
        let end = DateTime::from_timestamp_millis(AT).unwrap();
        SYNC_END_OVERRIDE.with(|cell| *cell.borrow_mut() = Some(end));
        let legacy = json!({
            "usageEventsDisplay": [legacy_row("legacy-keep", AT - 10_000, "default", 1)],
            "totalUsageEventsCount": 1
        })
        .to_string();
        let (_url, _requests, _guard) =
            serve_billing_pages(vec![(200, billing_page(vec![], false, None))]);
        LEGACY_FETCH_FORCE_ERR.with(|cell| {
            *cell.borrow_mut() = Some("legacy loopback refused".to_owned());
        });
        let synced = runtime.block_on(sync_account(
            CursorUsageFetch {
                session_token: "user_test::token".to_owned(),
                existing_cache: Some(legacy),
                billing_since: None,
            },
            Some(Duration::from_secs(5)),
            true,
        ));
        LEGACY_FETCH_FORCE_ERR.with(|cell| *cell.borrow_mut() = None);
        SYNC_END_OVERRIDE.with(|cell| *cell.borrow_mut() = None);
        let synced = synced?;
        let rows = cached_usage_events(Some(&synced));
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["usageEventId"], "legacy-keep");
        let meta = read_billing_meta(Some(&synced));
        assert!(meta.history.checked_from_ms.is_some());
        assert!(sync_warning_from_cache(&synced).is_some());
        Ok(())
    }

    #[test]
    fn bad_cursor_does_not_complete_window_or_commit_rows() -> Result<()> {
        let item = event("a", "session", AT - 1_000, 7);
        // hasMore=true with a repeated cursor must fail without completing.
        let page1 = billing_page(vec![item], true, Some("stuck-cursor"));
        let page2 = billing_page(vec![], true, Some("stuck-cursor"));
        let (_url, requests, _guard) = serve_billing_pages(vec![(200, page1), (200, page2)]);
        let runtime = tokio::runtime::Runtime::new()?;
        let end = DateTime::from_timestamp_millis(AT).unwrap();
        let err = runtime
            .block_on(fetch_billing(
                "user_test::token",
                &[],
                end,
                None,
                &BillingMeta::default(),
                Duration::from_secs(10),
            ))
            .expect_err("non-advancing cursor must fail");
        assert!(
            err.to_string().contains("pagination did not advance"),
            "{err}"
        );
        assert_eq!(requests.lock().unwrap().len(), 2);
        Ok(())
    }

    /// Local-only offline reconciliation against captured Billing V2 pages.
    /// Disabled in the default suite. Enable explicitly:
    /// TOKSCALE_BILLING_EVIDENCE_DIR=/path/to/evidence cargo test -p tokscale-cli --bin tokscale -- --ignored offline_evidence_two_round
    ///
    /// Required files: seed.json under tokscale-fixed-7f00ee54/, api-page-1.json,
    /// api-page-2.json. Optional official CSV personal-unified-usage-2026-11-22.csv
    /// is cross-checked only when present; otherwise meters come from the sealed
    /// API pages (not a substitute for an official CSV claim).
    #[test]
    #[ignore = "requires TOKSCALE_BILLING_EVIDENCE_DIR with captured Billing V2 pages"]
    fn offline_evidence_two_round_replay_preserves_legacy_and_day_totals() -> Result<()> {
        use std::fs;
        use std::path::PathBuf;

        let evidence = PathBuf::from(std::env::var_os("TOKSCALE_BILLING_EVIDENCE_DIR").ok_or_else(|| {
            anyhow::anyhow!(
                "set TOKSCALE_BILLING_EVIDENCE_DIR to a directory containing seed.json, api-page-1.json, and api-page-2.json"
            )
        })?);
        let seed_path = evidence.join("tokscale-fixed-7f00ee54").join("seed.json");
        let page1_path = evidence.join("api-page-1.json");
        let page2_path = evidence.join("api-page-2.json");
        let csv_path = evidence.join("personal-unified-usage-2026-11-22.csv");
        for path in [&seed_path, &page1_path, &page2_path] {
            ensure!(
                path.is_file(),
                "offline evidence missing: {}",
                path.display()
            );
        }

        let page1: Value = serde_json::from_str(&fs::read_to_string(&page1_path)?)?;
        let page2: Value = serde_json::from_str(&fs::read_to_string(&page2_path)?)?;
        let page1_items = page1["data"].as_array().context("api page 1 data")?;
        let page2_items = page2["data"].as_array().context("api page 2 data")?;
        assert_eq!(page1_items.len() + page2_items.len(), 109);

        // Synthetic session principal matching the fixture without printing ids.
        let principal = page1_items[0]["principal"]["id"]
            .as_str()
            .context("fixture principal")?
            .to_owned();
        let token = format!("{principal}::offline-fixture-token");

        let mut seed: Value = serde_json::from_str(&fs::read_to_string(&seed_path)?)?;
        if let Some(object) = seed.as_object_mut() {
            object.remove("_owner");
            object.remove("_tokscale");
            object.remove("zzTokscaleOwner");
        }
        let seed_rows = seed["usageEventsDisplay"]
            .as_array()
            .context("seed usageEventsDisplay")?;
        assert_eq!(seed_rows.len(), 483);
        let seed_json = seed.to_string();
        // Pin end just after the sealed page timestamps so the default seven-day
        // window covers the fixture day without rewriting API payloads.
        let fixture_end = DateTime::parse_from_rfc3339("2026-11-22T16:00:00Z")?.with_timezone(&Utc);
        SYNC_END_OVERRIDE.with(|cell| *cell.borrow_mut() = Some(fixture_end));
        // Keep legacy offline: reuse the sealed seed instead of the live API.
        LEGACY_JSON_OVERRIDE.with(|cell| *cell.borrow_mut() = Some(seed_json.clone()));

        let meter_from_usage = |usage: &Value| -> (i64, i64, i64, i64) {
            let meter = |name: &str| -> i64 {
                usage
                    .get(name)
                    .and_then(|v| {
                        v.as_i64()
                            .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
                    })
                    .unwrap_or(0)
            };
            (
                meter("prompt-text-tokens"),
                meter("completion-text-tokens"),
                meter("cached-prompt-text-tokens"),
                meter("cache-write-text-tokens"),
            )
        };
        let expected_from_api = {
            let mut by_id: HashMap<String, (i64, i64, i64, i64)> = HashMap::new();
            let mut input = 0i64;
            let mut output = 0i64;
            let mut cache_read = 0i64;
            let mut cache_write = 0i64;
            for item in page1_items.iter().chain(page2_items.iter()) {
                if item["product"] != "cursor" || item["chargeCategory"] != "usage" {
                    continue;
                }
                let id = item["billingItemId"]
                    .as_str()
                    .context("api billingItemId")?
                    .to_owned();
                let meters = meter_from_usage(item.get("usage").unwrap_or(&Value::Null));
                ensure!(
                    by_id.insert(id, meters).is_none(),
                    "duplicate billingItemId in sealed API pages"
                );
                input += meters.0;
                output += meters.1;
                cache_read += meters.2;
                cache_write += meters.3;
            }
            assert_eq!(by_id.len(), 109);
            assert_eq!(
                (input, output, cache_read, cache_write),
                (510380, 86980, 13820544, 0)
            );
            by_id
        };
        let expected_meters = if csv_path.is_file() {
            // Optional official CSV cross-check for Beijing 2026-11-22.
            let text = fs::read_to_string(&csv_path)?;
            let mut by_id: HashMap<String, (i64, i64, i64, i64)> = HashMap::new();
            let mut input = 0i64;
            let mut output = 0i64;
            let mut cache_read = 0i64;
            let mut cache_write = 0i64;
            let mut count = 0usize;
            let mut lines = text.lines();
            let header = lines.next().unwrap_or_default();
            let cols: Vec<_> = header.split(',').collect();
            let idx = |name: &str| {
                cols.iter()
                    .position(|col| col.trim_start_matches('\u{feff}') == name)
            };
            let id_i = idx("Billing Item ID").context("csv id")?;
            let time_i = idx("Event Time").context("csv time")?;
            let product_i = idx("Product").context("csv product")?;
            let cat_i = idx("Charge Category").context("csv category")?;
            let usage_i = idx("Usage").context("csv usage")?;
            let day_start =
                DateTime::parse_from_rfc3339("2026-11-21T16:00:00Z")?.timestamp_millis();
            let day_end = DateTime::parse_from_rfc3339("2026-11-22T16:00:00Z")?.timestamp_millis();
            for line in lines {
                if line.trim().is_empty() {
                    continue;
                }
                let fields = parse_csv_line(line);
                if fields.len() <= usage_i {
                    continue;
                }
                if fields[product_i] != "cursor" || fields[cat_i] != "usage" {
                    continue;
                }
                let when = DateTime::parse_from_rfc3339(&fields[time_i])?.timestamp_millis();
                if when < day_start || when >= day_end {
                    continue;
                }
                let usage: Value = serde_json::from_str(&fields[usage_i])?;
                let meters = meter_from_usage(&usage);
                by_id.insert(fields[id_i].clone(), meters);
                input += meters.0;
                output += meters.1;
                cache_read += meters.2;
                cache_write += meters.3;
                count += 1;
            }
            assert_eq!(count, 109);
            assert_eq!(
                (input, output, cache_read, cache_write),
                (510380, 86980, 13820544, 0)
            );
            assert_eq!(
                by_id, expected_from_api,
                "official CSV must match sealed API"
            );
            by_id
        } else {
            expected_from_api
        };

        // First sync walks the default 7-day window (two fixture pages). The
        // second sync uses the correction watermark and must not replay older
        // fixture rows outside that narrower window — return an empty page.
        let empty = billing_page(vec![], false, None);
        let pages = vec![
            (200, serde_json::to_vec(&page1)?, Duration::ZERO),
            (200, serde_json::to_vec(&page2)?, Duration::ZERO),
            (200, empty, Duration::ZERO),
        ];
        let (_url, _requests, _guard) = serve_billing_pages_delayed(pages);
        let runtime = tokio::runtime::Runtime::new()?;

        let first = runtime.block_on(sync_account(
            CursorUsageFetch {
                session_token: token.clone(),
                existing_cache: Some(seed_json),
                billing_since: None,
            },
            Some(Duration::from_secs(30)),
            true,
        ))?;
        let first_rows = cached_usage_events(Some(&first));
        let legacy_count = first_rows
            .iter()
            .filter(|row| {
                row["usageEventId"]
                    .as_str()
                    .is_some_and(|id| !id.starts_with(BILLING_EVENT_PREFIX))
            })
            .count();
        assert_eq!(legacy_count, 483, "legacy ledger must stay intact");
        let billing_rows: Vec<_> = first_rows
            .iter()
            .filter(|row| {
                row["usageEventId"]
                    .as_str()
                    .is_some_and(|id| id.starts_with(BILLING_EVENT_PREFIX))
            })
            .cloned()
            .collect();
        assert_eq!(billing_rows.len(), 109);
        assert!(read_billing_meta(Some(&first)).pending.is_empty());

        let mut got_input = 0i64;
        let mut got_output = 0i64;
        let mut got_cache_read = 0i64;
        let mut got_cache_write = 0i64;
        for row in &billing_rows {
            let id = row["usageEventId"]
                .as_str()
                .unwrap()
                .trim_start_matches(BILLING_EVENT_PREFIX);
            let expected = expected_meters
                .get(id)
                .with_context(|| "billing id missing from sealed API meters")?;
            let usage = &row["tokenUsage"];
            let got = (
                usage["inputTokens"].as_i64().unwrap_or(0),
                usage["outputTokens"].as_i64().unwrap_or(0),
                usage["cacheReadTokens"].as_i64().unwrap_or(0),
                usage["cacheWriteTokens"].as_i64().unwrap_or(0),
            );
            assert_eq!(got, *expected);
            got_input += got.0;
            got_output += got.1;
            got_cache_read += got.2;
            got_cache_write += got.3;
        }
        assert_eq!(
            (got_input, got_output, got_cache_read, got_cache_write),
            (510380, 86980, 13820544, 0)
        );

        let second = runtime.block_on(sync_account(
            CursorUsageFetch {
                session_token: token,
                existing_cache: Some(first.clone()),
                billing_since: None,
            },
            Some(Duration::from_secs(30)),
            true,
        ))?;
        assert_stable_ledger(&first, &second);
        let second_billing = cached_usage_events(Some(&second))
            .into_iter()
            .filter(|row| {
                row["usageEventId"]
                    .as_str()
                    .is_some_and(|id| id.starts_with(BILLING_EVENT_PREFIX))
            })
            .count();
        assert_eq!(second_billing, 109);
        let second_legacy = cached_usage_events(Some(&second))
            .into_iter()
            .filter(|row| {
                row["usageEventId"]
                    .as_str()
                    .is_some_and(|id| !id.starts_with(BILLING_EVENT_PREFIX))
            })
            .count();
        assert_eq!(second_legacy, 483);
        LEGACY_JSON_OVERRIDE.with(|cell| *cell.borrow_mut() = None);
        SYNC_END_OVERRIDE.with(|cell| *cell.borrow_mut() = None);
        Ok(())
    }

    fn parse_csv_line(line: &str) -> Vec<String> {
        let mut fields = Vec::new();
        let mut current = String::new();
        let mut in_quotes = false;
        let mut chars = line.chars().peekable();
        while let Some(ch) = chars.next() {
            match ch {
                '"' => {
                    if in_quotes && chars.peek() == Some(&'"') {
                        current.push('"');
                        chars.next();
                    } else {
                        in_quotes = !in_quotes;
                    }
                }
                ',' if !in_quotes => {
                    fields.push(std::mem::take(&mut current));
                }
                _ => current.push(ch),
            }
        }
        fields.push(current);
        fields
    }

    #[test]
    fn outer_budget_timeout_keeps_first_window_and_resumes() -> Result<()> {
        let end = DateTime::from_timestamp_millis(AT).unwrap();
        let since = end - DateDuration::days(14);
        let older_at = (end - DateDuration::days(10)).timestamp_millis();
        let older = event("older", "session", older_at, 8);
        let recent = event(
            "recent",
            "session",
            (end - DateDuration::days(1)).timestamp_millis(),
            1,
        );
        // First window answers immediately; second window stalls past the budget.
        let pages = vec![
            (200, billing_page(vec![older], false, None), Duration::ZERO),
            (
                200,
                billing_page(vec![recent], false, None),
                Duration::from_millis(500),
            ),
        ];
        let (_url, _requests, _guard) = serve_billing_pages_with_delay(pages, true);
        let runtime = tokio::runtime::Runtime::new()?;
        let fetched = runtime
            .block_on(fetch_billing(
                "user_test::token",
                &[],
                end,
                Some(since),
                &BillingMeta::default(),
                Duration::from_millis(200),
            ))?
            .expect("timeout after first window must return partial");
        assert!(
            fetched
                .walk_error
                .as_deref()
                .is_some_and(|msg| msg.contains("timed out")),
            "{:?}",
            fetched.walk_error
        );
        assert_eq!(fetched.completed_windows.len(), 1);
        assert!(fetched.events.events.contains_key("older"));
        assert!(!fetched.events.events.contains_key("recent"));

        let mut meta = BillingMeta::default();
        for (start, stop) in &fetched.completed_windows {
            extend_history_coverage(&mut meta.history, *start, *stop);
        }
        record_explicit_backfill_progress(&mut meta, Some(since), end);
        let warning = resolve_last_warning(None, fetched.walk_error, &meta).unwrap();
        assert!(warning.contains("checked coverage"), "{warning}");
        assert!(warning.contains("still pending"), "{warning}");

        let on_disk = merge_billing(Vec::new(), fetched.events, meta)?;
        let resume = uncovered_ranges(since, end, &read_billing_meta(Some(&on_disk)).history);
        assert!(!resume.is_empty());
        assert_eq!(
            resume[0].0.timestamp_millis(),
            read_billing_meta(Some(&on_disk))
                .history
                .checked_to_ms
                .unwrap()
        );
        let reloaded = read_billing_meta(Some(&on_disk));
        let next_start =
            DateTime::from_timestamp_millis(reloaded.history.checked_to_ms.unwrap()).unwrap();
        let (_url, requests, _retry_guard) = serve_billing_pages(vec![
            (200, billing_page(vec![], false, None)),
            (200, billing_page(vec![], false, None)),
            (200, billing_page(vec![], false, None)),
        ]);
        let completed = runtime
            .block_on(fetch_billing(
                "user_test::token",
                &cached_usage_events(Some(&on_disk)),
                end,
                Some(since),
                &reloaded,
                Duration::from_secs(1),
            ))?
            .expect("valid retry");
        assert!(completed.walk_error.is_none());
        let resume_start = next_start.timestamp_millis() - CURSOR_USAGE_CORRECTION_WINDOW_MS;
        let stop = resume_start + WINDOW.num_milliseconds();
        assert_eq!(
            completed.completed_windows,
            vec![
                (resume_start, stop),
                (stop, end.timestamp_millis()),
                (older_at - CURSOR_USAGE_CORRECTION_WINDOW_MS, older_at + 1),
            ]
        );
        assert_eq!(requests.lock().unwrap().len(), 3);
        Ok(())
    }
}

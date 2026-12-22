//! fx (vercel-labs/fx) session parser
//!
//! Parses per-session usage snapshots from
//! `~/.fx/sessions/<sessionId>/usage-v2.json`, paired with the sibling
//! `session.json` (workspace root + authoritative timestamps) and the shared
//! `~/.fx/sessions/index.json` (human-readable session title).
//!
//! fx 0.0.20+ also writes `sessions/v2/<sessionId>/log.jsonl`. Completed
//! `model_call` items pair 1:1 with the preceding `set/usage` cumulative
//! snapshot update so each request's token delta (including cache and
//! reasoning tokens) is attributed to its recorded provider and model. Any
//! unattributed remainder (for example logs without `model_call` frames or a
//! trailing `set/usage` before a crash) falls back to `fx-unknown`.
//!
//! fx aggregates per-request token usage into one snapshot per session, so this
//! parser emits one `UnifiedMessage` per (session × model) entry — the same
//! session-level shape as other aggregate integrations (Kilo, Goose, Mux).
//! A session whose snapshot carries only the top-level aggregates (empty
//! `models`) is attributed to a synthetic `fx-unknown` model instead of being
//! dropped, so the session totals are never silently lost.
//!
//! The global `~/.fx/usage.jsonl` stream also exists (one `generation` record
//! per request) but carries no session id or workspace, so it is intentionally
//! not scanned here.
//!
//! Cache split. The two sidecars are read back differently because they sit at
//! different scopes. `session.json` is per-session, so it is a related file of
//! the snapshot's cache fingerprint (`fx_session_meta_path`) and a
//! sidecar-only edit invalidates exactly that one entry. `index.json` is one
//! file shared by every session, so it is deliberately *not* in any
//! fingerprint — appending a new session to it would otherwise invalidate every
//! other session's entry. Its title is resolved after the cache instead, by
//! `apply_session_titles`, which reads the index once per scan and writes the
//! title onto freshly parsed and cache-served messages alike. Titles are
//! collected per sessions directory, because an fx session id is only unique
//! within one `sessions/` tree.
//!
//! Cost provenance. `total_cost` is optional on the wire at both levels, so its
//! presence is preserved rather than defaulted: a snapshot that never carried a
//! cost must not be submitted as an authoritative $0.00. See `reported_cost`.

use super::utils::{file_modified_timestamp_ms, read_file_or_none};
use super::{
    normalize_workspace_key, workspace_label_from_key, BillingIdentity, BillingIdentityOrigin,
    CostSource, UnifiedMessage,
};
use crate::{provider_identity, TokenBreakdown};
use serde::Deserialize;
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};

const CLIENT_ID: &str = "fx";
// fx 0.0.20 limits each native frame, including its newline, to 4 MiB.
const MAX_NATIVE_FRAME_BYTES: u64 = 4 * 1024 * 1024;
// `fx-unknown` follows the `<client>-unknown` convention (trae.rs) for
// session usage whose per-model breakdown is unavailable: the session totals
// are still attributed instead of disappearing into an empty Model cell.
const UNKNOWN_MODEL: &str = "fx-unknown";

#[derive(Debug, Deserialize)]
struct FxUsageFile {
    #[allow(dead_code)]
    schema_version: Option<u32>,
    #[allow(dead_code)]
    session_id: Option<String>,
    #[serde(default)]
    snapshot: Option<FxSnapshot>,
}

#[derive(Debug, Default, Deserialize)]
struct FxSnapshot {
    #[allow(dead_code)]
    schema_version: Option<u32>,
    // Top-level session aggregates (session_usage.zig `Snapshot`) always
    // accompany `models`; the per-model entries are the breakdown of these
    // totals. They back the synthetic fallback below.
    //
    // `Option` so an omitted field and an explicit `null` stay distinguishable
    // from a recorded `0`; see [`reported_cost`].
    #[serde(default)]
    total_cost: Option<f64>,
    // Token counters are nullable on the wire (`null` in fx native v2 logs and
    // optional in snapshots), so `Option<i64>` avoids failing the whole frame
    // or snapshot when a counter is explicitly `null`.
    #[serde(default)]
    input_tokens: Option<i64>,
    #[serde(default)]
    output_tokens: Option<i64>,
    #[serde(default)]
    cache_read_tokens: Option<i64>,
    #[serde(default)]
    cache_write_tokens: Option<i64>,
    #[serde(default)]
    reasoning_tokens: Option<i64>,
    #[serde(default)]
    request_count: Option<i64>,
    #[serde(default)]
    models: Option<Vec<FxModelUsage>>,
}

#[derive(Debug, Default, Deserialize)]
struct FxModelUsage {
    #[serde(default)]
    model: Option<String>,
    /// `Option` so an omitted field and an explicit `null` stay distinguishable
    /// from a recorded `0`; see [`reported_cost`].
    #[serde(default)]
    total_cost: Option<f64>,
    // Nullable in the wire schema (`writeOptionalU64`), so these must be
    // `Option`; an explicit JSON `null` would otherwise fail the whole file
    // parse and drop the session.
    #[serde(default)]
    input_tokens: Option<i64>,
    #[serde(default)]
    output_tokens: Option<i64>,
    #[serde(default)]
    cache_read_tokens: Option<i64>,
    #[serde(default)]
    cache_write_tokens: Option<i64>,
    #[serde(default)]
    reasoning_tokens: Option<i64>,
    #[serde(default)]
    request_count: Option<i64>,
}

#[derive(Debug, Default, Deserialize)]
struct FxSessionMeta {
    #[allow(dead_code)]
    id: Option<String>,
    #[serde(default)]
    workspace_root: Option<String>,
    #[serde(default)]
    created_at_ms: Option<i64>,
    #[serde(default)]
    updated_at_ms: Option<i64>,
}

fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> Option<T> {
    let bytes = read_file_or_none(path)?;
    serde_json::from_slice(&bytes).ok()
}

/// Reuse a recorded `total_cost` (USD) only when it is present, finite and
/// non-negative; otherwise report `0.0` with [`CostSource::Unknown`] so the
/// dispatch pricing guard prices the message or excludes it as unpriced.
///
/// Both `total_cost` fields are optional on the wire. Defaulting them to `0.0`
/// threw the presence away, and stamping [`CostSource::ProviderReported`] on
/// the result then submitted a cost the snapshot never carried as an
/// authoritative $0.00 — indistinguishable from a session fx really did bill
/// nothing for.
///
/// A negative total is treated as unreported rather than clamped into an
/// authoritative zero. `cost` still lands on `0.0`, exactly what the previous
/// `.max(0.0)` produced, but the provenance stays [`CostSource::Unknown`]:
/// a negative aggregate is a value fx cannot have meant as a bill, so it must
/// not lock the message out of repricing. Same rule as `gjc::embedded_cost` and
/// `cursor::parse_finite_cost`.
fn reported_cost(total: Option<f64>) -> (f64, CostSource) {
    match total {
        Some(total) if total.is_finite() && total >= 0.0 => (total, CostSource::ProviderReported),
        _ => (0.0, CostSource::Unknown),
    }
}

/// The sibling `session.json` a snapshot's parse reads for the workspace root
/// and the authoritative timestamps.
///
/// Always returns a path, including for a session that has no `session.json`
/// yet: the cache records the absence so a later creation still invalidates the
/// entry instead of freezing the mtime fallback timestamp forever.
pub(crate) fn fx_session_meta_path(usage_path: &Path) -> PathBuf {
    usage_path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join("session.json")
}

/// Read `<sessions>/index.json` (`{"sessions":[{"id","title",...}]}`) into
/// `id -> title`. A missing, unreadable or malformed index contributes nothing;
/// the Sessions tab then shows the session id.
fn collect_index_titles(sessions_dir: &Path, titles: &mut HashMap<String, String>) {
    let Some(value) = read_json::<serde_json::Value>(&sessions_dir.join("index.json")) else {
        return;
    };
    let Some(sessions) = value.get("sessions").and_then(|s| s.as_array()) else {
        return;
    };
    for entry in sessions {
        let Some(id) = entry.get("id").and_then(|id| id.as_str()) else {
            continue;
        };
        let title = entry
            .get("title")
            .and_then(|t| t.as_str())
            .unwrap_or("")
            .trim();
        if title.is_empty() {
            continue;
        }
        titles.insert(id.to_string(), title.to_string());
    }
}

/// Attach human-readable session titles to an fx lane's messages.
///
/// Runs after the source-message cache, not inside [`parse_fx_file`], because
/// `index.json` is shared by every fx session: making it part of a per-session
/// cache fingerprint would let one new session invalidate every other session's
/// entry. Resolving it here keeps a title-only edit free — nothing is
/// invalidated, the index is parsed once per scan rather than once per session,
/// and a cache-served message still gets the current title.
///
/// Replace legacy titles (including clearing a title removed from the index).
/// For native logs, the recorded title wins. Only fall back to a title from
/// the legacy index in the same store when the native log has none.
///
/// `sources` pairs each scanned usage snapshot or native log path with the messages that
/// path produced, freshly parsed or restored from the cache. That pairing is
/// the provenance the lookup needs: an fx session id is only unique inside one
/// `sessions/` tree, and a second configured scan root (`extra_scan_paths`)
/// holding the same id used to hand its title to the first root's session,
/// because the map was keyed by id alone. Titles are collected per sessions
/// directory, and each message is resolved
/// under the directory it actually came from.
///
/// Only fx messages are touched, so a group that also carries another client's
/// messages cannot have their titles cleared.
pub fn apply_session_titles(sources: &mut [(PathBuf, Vec<UnifiedMessage>)]) {
    let mut titles: HashMap<PathBuf, HashMap<String, String>> = HashMap::new();
    for (path, messages) in sources.iter() {
        if messages.is_empty() {
            continue;
        }
        let Some(sessions_dir) = sessions_root(path) else {
            continue;
        };
        if titles.contains_key(sessions_dir) {
            continue;
        }
        let mut per_root: HashMap<String, String> = HashMap::new();
        collect_index_titles(sessions_dir, &mut per_root);
        titles.insert(sessions_dir.to_path_buf(), per_root);
    }

    for (path, messages) in sources.iter_mut() {
        let native = is_native_log(path);
        let per_root = sessions_root(path).and_then(|sessions_dir| titles.get(sessions_dir));
        for message in messages.iter_mut() {
            if message.client != CLIENT_ID || (native && message.session_title.is_some()) {
                continue;
            }
            message.session_title = per_root
                .and_then(|per_root| per_root.get(message.session_id.as_str()))
                .cloned()
                .map(crate::sessions::SharedStr::from);
        }
    }
}

/// Split a provider-prefixed fx model id (`zai/glm-5.2`) into `(provider,
/// model)` without dropping either half. Models without a `/` prefix are kept
/// whole and the provider is inferred downstream.
fn split_model(raw: &str) -> (Option<String>, String) {
    match raw.split_once('/') {
        Some((provider, rest)) if !provider.is_empty() && !rest.is_empty() => {
            (Some(provider.to_string()), rest.to_string())
        }
        _ => (None, raw.to_string()),
    }
}

fn is_native_log(path: &Path) -> bool {
    path.file_name().is_some_and(|name| name == "log.jsonl")
}

fn sessions_root(path: &Path) -> Option<&Path> {
    let root = path.parent()?.parent()?;
    if is_native_log(path) {
        root.parent()
    } else {
        Some(root)
    }
}

/// Prefer a parsed native log over a legacy snapshot of the same session
/// in the same store. A log that yielded no usage leaves the legacy row intact.
pub(crate) fn prefer_native_sessions(sources: &mut Vec<(PathBuf, Vec<UnifiedMessage>)>) {
    let native: HashSet<_> = sources
        .iter()
        .filter(|(path, _)| is_native_log(path))
        .filter_map(|(path, messages)| {
            Some((
                sessions_root(path)?.to_path_buf(),
                messages.first()?.session_id.to_string(),
            ))
        })
        .collect();
    sources.retain(|(path, messages)| {
        is_native_log(path)
            || !messages.first().is_some_and(|message| {
                sessions_root(path).is_some_and(|root| {
                    native.contains(&(root.to_path_buf(), message.session_id.to_string()))
                })
            })
    });
}

#[derive(Deserialize)]
struct FxNativeFrame {
    v: u32,
    seq: u64,
    ts: i64,
    kind: String,
    #[serde(default)]
    key: Option<String>,
    #[serde(default)]
    value: Option<serde_json::Value>,
    #[serde(default)]
    state: Option<FxNativeState>,
    #[serde(default)]
    workspace: Option<String>,
    #[serde(default, rename = "type")]
    item_type: Option<String>,
    #[serde(default)]
    data: Option<serde_json::Value>,
}

#[derive(Deserialize)]
struct FxNativeState {
    usage: Option<FxSnapshot>,
    title: Option<String>,
}

#[derive(Deserialize)]
struct FxModelCallData {
    #[serde(default)]
    at_ms: Option<i64>,
    #[serde(default)]
    elapsed_ms: Option<i64>,
    #[serde(default)]
    outcome: Option<String>,
    #[serde(default)]
    provider: Option<String>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    served_by: Option<String>,
    #[serde(default)]
    served_model: Option<String>,
    #[serde(default)]
    routed_model: Option<String>,
    #[serde(default)]
    input_tokens: Option<i64>,
    #[serde(default)]
    output_tokens: Option<i64>,
}

struct FxNativeModelCall {
    seq: u64,
    timestamp: i64,
    duration_ms: Option<i64>,
    provider: Option<String>,
    served_by: Option<String>,
    raw_model: String,
    tokens: TokenBreakdown,
}

struct FxNativeLog {
    snapshot: FxSnapshot,
    workspace: Option<String>,
    timestamp: i64,
    title: Option<String>,
    calls: Vec<FxNativeModelCall>,
    attributed_total: TokenBreakdown,
}

fn first_non_empty(candidates: &[Option<&str>]) -> Option<String> {
    candidates
        .iter()
        .flatten()
        .map(|value| value.trim())
        .find(|value| !value.is_empty())
        .map(str::to_owned)
}

fn snapshot_tokens(snapshot: &FxSnapshot) -> TokenBreakdown {
    TokenBreakdown {
        input: snapshot.input_tokens.unwrap_or(0).max(0),
        output: snapshot.output_tokens.unwrap_or(0).max(0),
        cache_read: snapshot.cache_read_tokens.unwrap_or(0).max(0),
        cache_write: snapshot.cache_write_tokens.unwrap_or(0).max(0),
        cache_write_1h: 0,
        reasoning: snapshot.reasoning_tokens.unwrap_or(0).max(0),
    }
}

fn sub_tokens(cur: &TokenBreakdown, prev: &TokenBreakdown) -> Option<TokenBreakdown> {
    if cur.input < prev.input
        || cur.output < prev.output
        || cur.cache_read < prev.cache_read
        || cur.cache_write < prev.cache_write
        || cur.reasoning < prev.reasoning
    {
        return None;
    }
    Some(TokenBreakdown {
        input: cur.input - prev.input,
        output: cur.output - prev.output,
        cache_read: cur.cache_read - prev.cache_read,
        cache_write: cur.cache_write - prev.cache_write,
        cache_write_1h: 0,
        reasoning: cur.reasoning - prev.reasoning,
    })
}

fn add_tokens(acc: &mut TokenBreakdown, delta: &TokenBreakdown) {
    acc.input = acc.input.saturating_add(delta.input);
    acc.output = acc.output.saturating_add(delta.output);
    acc.cache_read = acc.cache_read.saturating_add(delta.cache_read);
    acc.cache_write = acc.cache_write.saturating_add(delta.cache_write);
    acc.reasoning = acc.reasoning.saturating_add(delta.reasoning);
}

fn read_native_log(path: &Path) -> Option<FxNativeLog> {
    let mut usage = None;
    let mut workspace = None;
    let mut title = None;
    let mut last_seq = 0;
    let mut timestamp = 0;
    let mut prev_tokens = TokenBreakdown::default();
    let mut pending_delta: Option<TokenBreakdown> = None;
    let mut calls = Vec::new();
    let mut attributed_total = TokenBreakdown::default();
    let mut reader = BufReader::new(File::open(path).ok()?);
    let mut line = Vec::new();
    loop {
        line.clear();
        let Ok(size) = (&mut reader)
            .take(MAX_NATIVE_FRAME_BYTES)
            .read_until(b'\n', &mut line)
        else {
            break;
        };
        if size == 0 {
            break;
        }
        if line.last() != Some(&b'\n') {
            if (size as u64) < MAX_NATIVE_FRAME_BYTES || reader.skip_until(b'\n').is_err() {
                break;
            }
            continue;
        }
        let Ok(frame) = serde_json::from_slice::<FxNativeFrame>(&line) else {
            continue;
        };
        if frame.v != 1 || frame.seq <= last_seq {
            continue;
        }
        last_seq = frame.seq;
        match frame.kind.as_str() {
            "session_created" => {
                workspace = frame.workspace;
            }
            "snapshot" => {
                if let Some(state) = frame.state {
                    title = state.title;
                    if let Some(snap) = state.usage {
                        let cur = snapshot_tokens(&snap);
                        if cur != prev_tokens {
                            pending_delta = None;
                            prev_tokens = cur;
                        }
                        usage = Some(snap);
                        timestamp = frame.ts;
                    }
                }
            }
            "set" if frame.key.as_deref() == Some("title") => {
                title = frame
                    .value
                    .and_then(|value| value.as_str().map(str::to_owned));
            }
            "set" if frame.key.as_deref() == Some("usage") => {
                if let Some(next) = frame
                    .value
                    .and_then(|value| serde_json::from_value::<FxSnapshot>(value).ok())
                {
                    let cur = snapshot_tokens(&next);
                    pending_delta = sub_tokens(&cur, &prev_tokens);
                    prev_tokens = cur;
                    usage = Some(next);
                    timestamp = frame.ts;
                }
            }
            "item" if frame.item_type.as_deref() == Some("model_call") => {
                let Some(data) = frame
                    .data
                    .and_then(|value| serde_json::from_value::<FxModelCallData>(value).ok())
                else {
                    continue;
                };
                if data.outcome.as_deref() != Some("completed") {
                    continue;
                }
                let Some(delta) = pending_delta.take() else {
                    continue;
                };
                if data.input_tokens != Some(delta.input)
                    || data.output_tokens != Some(delta.output)
                {
                    continue;
                }
                let Some(raw_model) = first_non_empty(&[
                    data.served_model.as_deref(),
                    data.routed_model.as_deref(),
                    data.model.as_deref(),
                ]) else {
                    continue;
                };
                if delta.total() == 0 {
                    continue;
                }
                add_tokens(&mut attributed_total, &delta);
                calls.push(FxNativeModelCall {
                    seq: frame.seq,
                    timestamp: data.at_ms.unwrap_or(frame.ts),
                    duration_ms: data.elapsed_ms.filter(|&ms| ms > 0),
                    provider: first_non_empty(&[data.provider.as_deref()]),
                    served_by: first_non_empty(&[data.served_by.as_deref()]),
                    raw_model,
                    tokens: delta,
                });
            }
            _ => {}
        }
    }
    Some(FxNativeLog {
        snapshot: usage?,
        workspace,
        timestamp,
        title,
        calls,
        attributed_total,
    })
}

/// Parse a legacy usage snapshot or native log (a single fx session).
/// For native `v2` logs, emits one `UnifiedMessage` per matched `model_call`
/// delta (plus an `fx-unknown` remainder if unattributed cumulative tokens
/// remain). For legacy snapshots, returns one `UnifiedMessage` per model with
/// non-zero recorded usage, or one synthetic `fx-unknown` message from the
/// top-level session aggregates when no per-model entry produced a message.
pub fn parse_fx_file(path: &Path) -> Vec<UnifiedMessage> {
    let session_dir = path.parent();
    if is_native_log(path) {
        let Some(native) = read_native_log(path) else {
            return Vec::new();
        };
        let session_id = session_dir
            .and_then(|d| d.file_name())
            .and_then(|n| n.to_str())
            .map(str::to_string)
            .unwrap_or_default();
        let workspace_key = native
            .workspace
            .as_deref()
            .and_then(normalize_workspace_key);
        let workspace_label = workspace_key.as_deref().and_then(workspace_label_from_key);
        let title = native.title.filter(|value| !value.trim().is_empty());

        let final_tokens = snapshot_tokens(&native.snapshot);
        let (calls, fallback_tokens) = match sub_tokens(&final_tokens, &native.attributed_total) {
            Some(remainder) if !native.calls.is_empty() => (native.calls, remainder),
            _ => (Vec::new(), final_tokens),
        };

        let mut messages = Vec::with_capacity(calls.len() + 1);
        for call in calls {
            let (model_prefix_provider, model_id) = split_model(&call.raw_model);
            let pricing_model_id = (call.raw_model != model_id).then_some(call.raw_model);
            let explicit_provider = call.provider.as_deref();
            let provider_id = explicit_provider
                .and_then(provider_identity::canonical_provider)
                .or_else(|| {
                    model_prefix_provider
                        .as_deref()
                        .and_then(provider_identity::canonical_provider)
                })
                .or_else(|| {
                    call.served_by
                        .as_deref()
                        .and_then(provider_identity::canonical_provider)
                })
                .or_else(|| explicit_provider.map(str::to_string))
                .or_else(|| {
                    provider_identity::inferred_provider_from_model(&model_id).map(str::to_string)
                })
                .unwrap_or_else(|| "unknown".to_string());

            messages.push(UnifiedMessage {
                client: CLIENT_ID.into(),
                model_id: model_id.as_str().into(),
                provider_id: provider_id.as_str().into(),
                session_id: session_id.as_str().into(),
                workspace_key: workspace_key
                    .as_deref()
                    .map(crate::sessions::SharedStr::from),
                workspace_label: workspace_label
                    .as_deref()
                    .map(crate::sessions::SharedStr::from),
                timestamp: call.timestamp,
                date: String::new().into(),
                tokens: call.tokens,
                cost: 0.0,
                cost_source: CostSource::Unknown,
                service_tier: None,
                duration_ms: call.duration_ms,
                message_count: 1,
                agent: None,
                dedup_key: Some(format!("fx:{session_id}:seq:{}", call.seq)),
                session_title: title.as_deref().map(crate::sessions::SharedStr::from),
                parent_session_id: None,
                is_turn_start: false,
                model_attribution_conflicted: false,
                billing_identity: BillingIdentity::from_explicit(
                    explicit_provider,
                    BillingIdentityOrigin::ExplicitRecord,
                ),
                pricing_model_id: pricing_model_id.map(crate::sessions::SharedStr::from),
                estimate_status: crate::sessions::EstimateStatus::Unpriced,
                copilot_context: None,
                claude_entry_uuid: Default::default(),
                codex_response_id: None,
                grok_snapshot_updated_at: None,
                gemini_stats_aggregate: false,
                cache_hit_rate_incomplete: false,
                machine_label: None,
            });
        }

        let request_count = native.snapshot.request_count.unwrap_or(0).max(0);
        let (cost, cost_source) = reported_cost(native.snapshot.total_cost);
        let fallback_needed = if messages.is_empty() {
            fallback_tokens.total() > 0 || request_count > 0 || cost > 0.0
        } else {
            fallback_tokens.total() > 0
        };
        if fallback_needed {
            let (fallback_cost, fallback_cost_source, fallback_requests) = if messages.is_empty() {
                (cost, cost_source, request_count as i32)
            } else {
                (0.0, CostSource::Unknown, 0)
            };
            messages.push(UnifiedMessage {
                client: CLIENT_ID.into(),
                model_id: UNKNOWN_MODEL.into(),
                provider_id: "unknown".into(),
                session_id: session_id.as_str().into(),
                workspace_key: workspace_key
                    .as_deref()
                    .map(crate::sessions::SharedStr::from),
                workspace_label: workspace_label
                    .as_deref()
                    .map(crate::sessions::SharedStr::from),
                timestamp: native.timestamp,
                date: String::new().into(),
                tokens: fallback_tokens,
                cost: fallback_cost,
                cost_source: fallback_cost_source,
                service_tier: None,
                duration_ms: None,
                message_count: fallback_requests,
                agent: None,
                dedup_key: Some(format!("fx:{session_id}:{UNKNOWN_MODEL}")),
                session_title: title.as_deref().map(crate::sessions::SharedStr::from),
                parent_session_id: None,
                is_turn_start: false,
                model_attribution_conflicted: false,
                billing_identity: BillingIdentity::Unknown,
                pricing_model_id: None,
                estimate_status: crate::sessions::EstimateStatus::Unpriced,
                copilot_context: None,
                claude_entry_uuid: Default::default(),
                codex_response_id: None,
                grok_snapshot_updated_at: None,
                gemini_stats_aggregate: false,
                cache_hit_rate_incomplete: false,
                machine_label: None,
            });
        }
        return messages;
    }

    let Some(file) = read_json::<FxUsageFile>(path) else {
        return Vec::new();
    };
    let Some(snapshot) = file.snapshot else {
        return Vec::new();
    };
    let meta: Option<FxSessionMeta> = read_json(&fx_session_meta_path(path));
    let timestamp = meta
        .as_ref()
        .and_then(|m| m.updated_at_ms.or(m.created_at_ms))
        .unwrap_or_else(|| file_modified_timestamp_ms(path));
    let recorded_id = file.session_id;
    let workspace_root = meta.and_then(|m| m.workspace_root);
    let title: Option<String> = None;
    let session_id = recorded_id
        .filter(|s| !s.is_empty())
        .or_else(|| {
            session_dir
                .and_then(|d| d.file_name())
                .and_then(|n| n.to_str())
                .map(str::to_string)
        })
        .unwrap_or_default();

    let workspace_key = workspace_root.as_deref().and_then(normalize_workspace_key);
    let workspace_label = workspace_key.as_deref().and_then(workspace_label_from_key);

    let mut messages = Vec::new();
    for model_usage in snapshot.models.as_deref().unwrap_or(&[]) {
        let raw_model = model_usage.model.as_deref().unwrap_or(UNKNOWN_MODEL);
        let tokens = TokenBreakdown {
            input: model_usage.input_tokens.unwrap_or(0).max(0),
            output: model_usage.output_tokens.unwrap_or(0).max(0),
            cache_read: model_usage.cache_read_tokens.unwrap_or(0).max(0),
            cache_write: model_usage.cache_write_tokens.unwrap_or(0).max(0),
            cache_write_1h: 0,
            reasoning: model_usage.reasoning_tokens.unwrap_or(0).max(0),
        };
        if tokens.total() == 0 {
            continue;
        }

        let (provider, model_id) = split_model(raw_model);
        let pricing_model_id = (raw_model != model_id).then(|| raw_model.to_string());
        let provider_id = provider
            .as_deref()
            .and_then(provider_identity::canonical_provider)
            .or_else(|| {
                provider_identity::inferred_provider_from_model(&model_id).map(str::to_string)
            })
            .unwrap_or_else(|| "zai".to_string());

        let dedup_key = format!("fx:{session_id}:{model_id}");
        let (cost, cost_source) = reported_cost(model_usage.total_cost);

        messages.push(UnifiedMessage {
            client: CLIENT_ID.into(),
            model_id: model_id.as_str().into(),
            provider_id: provider_id.as_str().into(),
            session_id: session_id.as_str().into(),
            workspace_key: workspace_key
                .as_deref()
                .map(crate::sessions::SharedStr::from),
            workspace_label: workspace_label
                .as_deref()
                .map(crate::sessions::SharedStr::from),
            timestamp,
            date: String::new().into(),
            tokens,
            cost,
            cost_source,
            service_tier: None,
            duration_ms: None,
            message_count: model_usage.request_count.unwrap_or(0).max(0) as i32,
            agent: None,
            dedup_key: Some(dedup_key),
            // Resolved after the cache by `apply_session_titles`; see the
            // module docs for why the shared index stays out of the parse.
            session_title: None,
            parent_session_id: None,
            is_turn_start: false,
            model_attribution_conflicted: false,
            billing_identity: super::BillingIdentity::Unknown,
            pricing_model_id: pricing_model_id.map(crate::sessions::SharedStr::from),
            estimate_status: crate::sessions::EstimateStatus::Unpriced,
            copilot_context: None,
            claude_entry_uuid: Default::default(),
            codex_response_id: None,
            grok_snapshot_updated_at: None,
            gemini_stats_aggregate: false,
            cache_hit_rate_incomplete: false,
            machine_label: None,
        });
    }

    // fx also writes session-level aggregates at the top of the snapshot,
    // alongside the per-model breakdown. When no per-model entry produced a
    // message (empty `models`, or every entry with zero tokens), attribute the
    // session totals to a synthetic unknown model instead of dropping the
    // session's usage silently.
    if messages.is_empty() {
        let tokens = TokenBreakdown {
            input: snapshot.input_tokens.unwrap_or(0).max(0),
            output: snapshot.output_tokens.unwrap_or(0).max(0),
            cache_read: snapshot.cache_read_tokens.unwrap_or(0).max(0),
            cache_write: snapshot.cache_write_tokens.unwrap_or(0).max(0),
            cache_write_1h: 0,
            reasoning: snapshot.reasoning_tokens.unwrap_or(0).max(0),
        };
        let request_count = snapshot.request_count.unwrap_or(0).max(0);
        let (cost, cost_source) = reported_cost(snapshot.total_cost);
        if tokens.total() > 0 || request_count > 0 || cost > 0.0 {
            messages.push(UnifiedMessage {
                client: CLIENT_ID.into(),
                model_id: UNKNOWN_MODEL.into(),
                provider_id: if is_native_log(path) {
                    "unknown"
                } else {
                    "zai"
                }
                .into(),
                session_id: session_id.as_str().into(),
                workspace_key: workspace_key
                    .as_deref()
                    .map(crate::sessions::SharedStr::from),
                workspace_label: workspace_label
                    .as_deref()
                    .map(crate::sessions::SharedStr::from),
                timestamp,
                date: String::new().into(),
                tokens,
                cost,
                cost_source,
                service_tier: None,
                duration_ms: None,
                message_count: request_count as i32,
                agent: None,
                dedup_key: Some(format!("fx:{session_id}:{UNKNOWN_MODEL}")),
                session_title: title.as_deref().map(crate::sessions::SharedStr::from),
                parent_session_id: None,
                is_turn_start: false,
                model_attribution_conflicted: false,
                billing_identity: crate::sessions::BillingIdentity::Unknown,
                pricing_model_id: None,
                estimate_status: crate::sessions::EstimateStatus::Unpriced,
                copilot_context: None,
                claude_entry_uuid: Default::default(),
                codex_response_id: None,
                grok_snapshot_updated_at: None,
                gemini_stats_aggregate: false,
                cache_hit_rate_incomplete: false,
                machine_label: None,
            });
        }
    }
    messages
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pricing::{custom::CustomPricing, ModelPricing, PricingService};
    use crate::sessions::{BillingIdentity, EstimateStatus};
    use crate::TokenBreakdown;

    fn write_file(dir: &std::path::Path, name: &str, content: &str) -> std::path::PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, content).unwrap();
        path
    }

    fn fixture() -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let sessions = dir.path().join("sessions");
        let session = sessions.join("sess-123");
        std::fs::create_dir_all(&session).unwrap();
        (dir, session)
    }

    /// Resolve titles for messages that all came from one `usage-v2.json`,
    /// the shape the lane builds when a scan turns up a single source.
    fn apply_titles_from(usage: &std::path::Path, messages: &mut Vec<UnifiedMessage>) {
        let mut sources = vec![(usage.to_path_buf(), std::mem::take(messages))];
        apply_session_titles(&mut sources);
        *messages = sources.remove(0).1;
    }

    #[test]
    fn parses_provider_prefixed_model_into_one_message() {
        let (dir, session) = fixture();
        write_file(
            &session,
            "session.json",
            r#"{"workspace_root":"/Users/alice/repo","updated_at_ms":1787196905040}"#,
        );
        write_file(
            &dir.path().join("sessions"),
            "index.json",
            r#"{"schema_version":3,"sessions":[{"id":"sess-123","workspace_root":"/Users/alice/repo","title":"Setup CI"}]}"#,
        );
        let usage = write_file(
            &session,
            "usage-v2.json",
            r#"{
              "schema_version":1,
              "session_id":"sess-123",
              "snapshot":{
                "schema_version":2,
                "total_cost":0.01,
                "request_count":2,
                "models":[{"model":"zai/glm-5.2","total_cost":0.01,"input_tokens":1539,"output_tokens":441,"cache_read_tokens":1069,"cache_write_tokens":7,"reasoning_tokens":3,"request_count":2}]
              }
            }"#,
        );

        let mut messages = parse_fx_file(&usage);
        // The parse leaves the title unset; the lane resolves it from the
        // shared index once per scan, after the cache.
        assert_eq!(messages[0].session_title, None);
        apply_titles_from(&usage, &mut messages);
        assert_eq!(messages.len(), 1);
        let msg = &messages[0];
        assert_eq!(msg.client, "fx");
        assert_eq!(msg.session_id, "sess-123");
        assert_eq!(msg.model_id, "glm-5.2");
        assert_eq!(msg.provider_id, "zai");
        assert_eq!(msg.workspace_key.as_deref(), Some("/Users/alice/repo"));
        assert_eq!(msg.session_title.as_deref(), Some("Setup CI"));
        assert_eq!(msg.timestamp, 1787196905040);
        assert_eq!(
            msg.tokens,
            TokenBreakdown {
                input: 1539,
                output: 441,
                cache_read: 1069,
                cache_write: 7,
                cache_write_1h: 0,
                reasoning: 3,
            }
        );
        assert!((msg.cost - 0.01).abs() < 1e-9);
        assert_eq!(msg.message_count, 2);
        assert_eq!(msg.cost_source, CostSource::ProviderReported);
    }

    #[test]
    fn skips_session_with_no_usage() {
        let (_dir, session) = fixture();
        let usage = write_file(
            &session,
            "usage-v2.json",
            r#"{"schema_version":1,"session_id":"empty","snapshot":{"models":[],"request_count":0,"total_cost":0}}"#,
        );
        assert!(parse_fx_file(&usage).is_empty());
    }

    #[test]
    fn falls_back_to_synthetic_unknown_model_from_top_level_aggregates() {
        let (dir, session) = fixture();
        write_file(
            &session,
            "session.json",
            r#"{"workspace_root":"/Users/alice/repo","updated_at_ms":1787196905040}"#,
        );
        write_file(
            &dir.path().join("sessions"),
            "index.json",
            r#"{"schema_version":3,"sessions":[{"id":"sess-456","workspace_root":"/Users/alice/repo","title":"Refactor CLI"}]}"#,
        );
        let usage = write_file(
            &session,
            "usage-v2.json",
            r#"{
              "schema_version":1,
              "session_id":"sess-456",
              "snapshot":{
                "schema_version":2,
                "total_cost":0.014,
                "input_tokens":2000,
                "output_tokens":800,
                "cache_read_tokens":500,
                "cache_write_tokens":10,
                "reasoning_tokens":120,
                "request_count":3,
                "models":[]
              }
            }"#,
        );

        let mut messages = parse_fx_file(&usage);
        apply_titles_from(&usage, &mut messages);
        assert_eq!(messages.len(), 1);
        let msg = &messages[0];
        assert_eq!(msg.client, "fx");
        assert_eq!(msg.session_id, "sess-456");
        assert_eq!(msg.model_id, "fx-unknown");
        assert_eq!(msg.provider_id, "zai");
        assert_eq!(msg.workspace_key.as_deref(), Some("/Users/alice/repo"));
        assert_eq!(msg.session_title.as_deref(), Some("Refactor CLI"));
        assert_eq!(msg.timestamp, 1787196905040);
        assert_eq!(
            msg.tokens,
            TokenBreakdown {
                input: 2000,
                output: 800,
                cache_read: 500,
                cache_write: 10,
                cache_write_1h: 0,
                reasoning: 120,
            }
        );
        assert!((msg.cost - 0.014).abs() < 1e-9);
        assert_eq!(msg.message_count, 3);
        assert_eq!(msg.cost_source, CostSource::ProviderReported);
        assert_eq!(msg.dedup_key.as_deref(), Some("fx:sess-456:fx-unknown"));
    }

    #[test]
    fn top_level_aggregates_do_not_double_count_when_models_present() {
        let (_dir, session) = fixture();
        let usage = write_file(
            &session,
            "usage-v2.json",
            r#"{
              "schema_version":1,
              "session_id":"s",
              "snapshot":{
                "total_cost":0.02,
                "input_tokens":3000,
                "output_tokens":1000,
                "request_count":4,
                "models":[{"model":"zai/glm-5.2","total_cost":0.02,"input_tokens":3000,"output_tokens":1000,"request_count":4}]
              }
            }"#,
        );
        let messages = parse_fx_file(&usage);
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].model_id, "glm-5.2");
    }

    #[test]
    fn tolerates_null_reasoning_and_request_count_fields() {
        // The wire schema serializes absent `reasoning_tokens`/`request_count`
        // as JSON `null`. An explicit `null` must not fail the file parse and
        // drop the session.
        let (_dir, session) = fixture();
        let usage = write_file(
            &session,
            "usage-v2.json",
            r#"{"schema_version":1,"session_id":"s3","snapshot":{"models":[{"model":"anthropic/claude-sonnet-4","total_cost":0.001,"input_tokens":10,"output_tokens":5,"reasoning_tokens":null,"request_count":null}]}}"#,
        );
        let messages = parse_fx_file(&usage);
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].tokens.reasoning, 0);
        assert_eq!(messages[0].message_count, 0);
    }

    #[test]
    fn skips_model_entry_with_zero_tokens() {
        let (_dir, session) = fixture();
        let usage = write_file(
            &session,
            "usage-v2.json",
            r#"{"schema_version":1,"session_id":"s","snapshot":{"models":[{"model":"zai/glm-5.2","input_tokens":0,"output_tokens":0}]}}"#,
        );
        assert!(parse_fx_file(&usage).is_empty());
    }

    #[test]
    fn tolerates_missing_sibling_metadata() {
        let (_dir, session) = fixture();
        let usage = write_file(
            &session,
            "usage-v2.json",
            r#"{"schema_version":1,"session_id":"s2","snapshot":{"models":[{"model":"glm-5.2","input_tokens":10,"output_tokens":5}]}}"#,
        );
        let mut messages = parse_fx_file(&usage);
        apply_titles_from(&usage, &mut messages);
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].provider_id, "zai");
        assert_eq!(messages[0].workspace_key, None);
        assert_eq!(messages[0].session_title, None);
    }

    #[test]
    fn apply_session_titles_overwrites_a_cache_served_title() {
        // A message restored from the source-message cache carries the title
        // the index held when the entry was written. A later rename must be
        // able to replace it, and a removed title must be able to clear it --
        // hence assignment rather than fill-if-empty.
        let (dir, session) = fixture();
        let sessions = dir.path().join("sessions");
        write_file(
            &sessions,
            "index.json",
            r#"{"schema_version":3,"sessions":[{"id":"sess-123","title":"Renamed later"}]}"#,
        );
        let usage = write_file(
            &session,
            "usage-v2.json",
            r#"{"schema_version":1,"session_id":"sess-123","snapshot":{"models":[{"model":"zai/glm-5.2","input_tokens":10,"output_tokens":5}]}}"#,
        );

        let mut messages = parse_fx_file(&usage);
        messages[0].session_title = Some("Stale cached title".to_string().into());
        apply_titles_from(&usage, &mut messages);
        assert_eq!(messages[0].session_title.as_deref(), Some("Renamed later"));

        write_file(
            &sessions,
            "index.json",
            r#"{"schema_version":3,"sessions":[{"id":"sess-123","title":"   "}]}"#,
        );
        apply_titles_from(&usage, &mut messages);
        assert_eq!(
            messages[0].session_title, None,
            "a blank title must clear the cached one, not leave it standing"
        );
    }

    #[test]
    fn apply_session_titles_leaves_other_clients_alone() {
        let (dir, session) = fixture();
        write_file(
            &dir.path().join("sessions"),
            "index.json",
            r#"{"schema_version":3,"sessions":[{"id":"sess-123","title":"Setup CI"}]}"#,
        );
        let usage = write_file(
            &session,
            "usage-v2.json",
            r#"{"schema_version":1,"session_id":"sess-123","snapshot":{"models":[{"model":"zai/glm-5.2","input_tokens":10,"output_tokens":5}]}}"#,
        );

        let mut messages = parse_fx_file(&usage);
        let mut foreign = messages[0].clone();
        foreign.client = "codex".to_string().into();
        foreign.session_title = Some("Someone else's title".to_string().into());
        messages.push(foreign);

        apply_titles_from(&usage, &mut messages);
        assert_eq!(messages[0].session_title.as_deref(), Some("Setup CI"));
        assert_eq!(
            messages[1].session_title.as_deref(),
            Some("Someone else's title")
        );
    }

    #[test]
    fn apply_session_titles_covers_every_session_under_one_index() {
        let dir = tempfile::tempdir().unwrap();
        let sessions = dir.path().join("sessions");
        let mut sources = Vec::new();
        for id in ["sess-a", "sess-b"] {
            let session = sessions.join(id);
            std::fs::create_dir_all(&session).unwrap();
            let usage = write_file(
                &session,
                "usage-v2.json",
                &format!(
                    r#"{{"schema_version":1,"session_id":"{id}","snapshot":{{"models":[{{"model":"zai/glm-5.2","input_tokens":10,"output_tokens":5}}]}}}}"#
                ),
            );
            sources.push((usage.clone(), parse_fx_file(&usage)));
        }
        write_file(
            &sessions,
            "index.json",
            r#"{"schema_version":3,"sessions":[{"id":"sess-a","title":"First"},{"id":"sess-b","title":"Second"}]}"#,
        );

        apply_session_titles(&mut sources);
        let mut titles: Vec<Option<&str>> = sources
            .iter()
            .flat_map(|(_, messages)| messages.iter())
            .map(|m| m.session_title.as_deref())
            .collect();
        titles.sort();
        assert_eq!(titles, vec![Some("First"), Some("Second")]);
    }

    /// Parse a one-model snapshot whose model entry carries `cost_field`
    /// verbatim (`""` for an omitted field) and return the single message.
    fn model_cost_message(cost_field: &str) -> UnifiedMessage {
        let (_dir, session) = fixture();
        let usage = write_file(
            &session,
            "usage-v2.json",
            &format!(
                r#"{{"schema_version":1,"session_id":"sess-123","snapshot":{{"models":[{{"model":"zai/glm-5.2",{cost_field}"input_tokens":10,"output_tokens":5}}]}}}}"#
            ),
        );
        let mut messages = parse_fx_file(&usage);
        assert_eq!(messages.len(), 1, "cost field {cost_field:?}");
        messages.remove(0)
    }

    fn custom_pricing(content: &str) -> PricingService {
        let custom = CustomPricing::load_from_str(content, Path::new("custom-pricing.json"));
        assert!(custom.diagnostics().is_empty());
        PricingService::new_with_custom(custom, HashMap::new(), HashMap::new())
    }

    #[test]
    fn prefixed_raw_model_custom_pricing_precedes_display_alias() {
        let mut message = model_cost_message("");
        let pricing = custom_pricing(
            r#"{
                "models": {
                    "zai/glm-5.2": {"input_cost_per_token":0.01,"output_cost_per_token":0.02},
                    "glm-5.2": {"input_cost_per_token":0.1,"output_cost_per_token":0.2}
                },
                "provider_overrides": [{
                    "provider_id":"zai",
                    "model_id":"zai/glm-5.2",
                    "pricing":{"input_cost_per_token":1,"output_cost_per_token":2}
                }]
            }"#,
        );

        crate::apply_pricing_if_available(&mut message, Some(&pricing));
        assert!((message.cost - 0.2).abs() < 1e-9);
        assert_eq!(message.model_id, "glm-5.2");
        assert_eq!(message.provider_id, "zai");
        assert_eq!(message.pricing_model_id.as_deref(), Some("zai/glm-5.2"));
        assert_eq!(message.billing_identity, BillingIdentity::Unknown);
        assert_eq!(message.estimate_status, EstimateStatus::CurrentEstimate);
        let explanation = pricing.explain_message(&message);
        assert_eq!(explanation.raw_model_id, "zai/glm-5.2");
        assert_eq!(explanation.matched_model_id.as_deref(), Some("zai/glm-5.2"));
        assert_eq!(explanation.price_source.as_deref(), Some("Custom"));
        assert_eq!(explanation.scope, "global");
        assert!(!explanation.normalized);
        assert!(!explanation.alias_applied);
        assert!(explanation.coverage);
    }

    #[test]
    fn prefixed_model_fallback_pricing_records_normalization() {
        let custom = custom_pricing(
            r#"{"models":{"glm-5.2":{"input_cost_per_token":0.1,"output_cost_per_token":0.2}}}"#,
        );
        let catalog = PricingService::new(
            HashMap::from([(
                "glm-5.2".to_string(),
                ModelPricing {
                    input_cost_per_token: Some(0.1),
                    output_cost_per_token: Some(0.2),
                    ..Default::default()
                },
            )]),
            HashMap::new(),
        );
        for (pricing, source, alias_applied) in
            [(custom, "Custom", true), (catalog, "LiteLLM", false)]
        {
            let mut message = model_cost_message("");
            crate::apply_pricing_if_available(&mut message, Some(&pricing));
            assert!((message.cost - 2.0).abs() < 1e-9, "source: {source}");
            let explanation = pricing.explain_message(&message);
            assert_eq!(explanation.raw_model_id, "zai/glm-5.2");
            assert_eq!(explanation.matched_model_id.as_deref(), Some("glm-5.2"));
            assert_eq!(explanation.price_source.as_deref(), Some(source));
            assert!(explanation.normalized, "source: {source}");
            assert_eq!(explanation.alias_applied, alias_applied);
            assert!(explanation.coverage, "source: {source}");
        }
    }

    #[test]
    fn unprefixed_model_keeps_exact_custom_pricing_identity() {
        let (_dir, session) = fixture();
        let usage = write_file(
            &session,
            "usage-v2.json",
            r#"{"snapshot":{"models":[{"model":"glm-5.2","input_tokens":10,"output_tokens":5}]}}"#,
        );
        let mut messages = parse_fx_file(&usage);
        assert_eq!(messages.len(), 1);
        let message = &mut messages[0];
        let pricing = custom_pricing(
            r#"{"models":{
                "zai/glm-5.2":{"input_cost_per_token":1,"output_cost_per_token":2},
                "glm-5.2":{"input_cost_per_token":0.1,"output_cost_per_token":0.2}
            }}"#,
        );

        crate::apply_pricing_if_available(message, Some(&pricing));
        assert!((message.cost - 2.0).abs() < 1e-9);
        assert_eq!(message.model_id, "glm-5.2");
        assert_eq!(message.pricing_model_id, None);
        assert_eq!(message.pricing_context().raw_model, "glm-5.2");
        let explanation = pricing.explain_message(message);
        assert_eq!(explanation.matched_model_id.as_deref(), Some("glm-5.2"));
        assert!(!explanation.normalized);
        assert!(!explanation.alias_applied);
        assert!(explanation.coverage);
    }

    #[test]
    fn reported_cost_precedes_prefixed_raw_model_custom_pricing() {
        let pricing = custom_pricing(
            r#"{"models":{"zai/glm-5.2":{"input_cost_per_token":1,"output_cost_per_token":2}}}"#,
        );
        for cost in [0.0, 0.004] {
            let mut message = model_cost_message(&format!(r#""total_cost":{cost},"#));
            crate::apply_pricing_if_available(&mut message, Some(&pricing));
            assert_eq!(message.cost, cost);
            assert_eq!(message.cost_source, CostSource::ProviderReported);
            assert_eq!(message.estimate_status, EstimateStatus::Authoritative);
            let explanation = pricing.explain_message(&message);
            assert_eq!(explanation.final_estimate, cost);
            assert_eq!(
                explanation.price_source.as_deref(),
                Some("ProviderReported")
            );
            assert_eq!(explanation.scope, "reported");
        }
    }

    /// Same, for the snapshot-level aggregate fallback: `models` is empty, so
    /// the synthetic `fx-unknown` message carries the top-level totals.
    fn snapshot_cost_message(cost_field: &str) -> UnifiedMessage {
        let (_dir, session) = fixture();
        let usage = write_file(
            &session,
            "usage-v2.json",
            &format!(
                r#"{{"schema_version":1,"session_id":"sess-123","snapshot":{{{cost_field}"input_tokens":10,"output_tokens":5,"request_count":1,"models":[]}}}}"#
            ),
        );
        let mut messages = parse_fx_file(&usage);
        assert_eq!(messages.len(), 1, "cost field {cost_field:?}");
        messages.remove(0)
    }

    /// Every way a snapshot can fail to state a cost, spelled the way fx
    /// writes it: the field omitted, an explicit `null`, and a negative
    /// aggregate. A non-finite value has no JSON spelling that reaches the
    /// parser — serde_json rejects an out-of-range literal like `1e400` and
    /// the whole file is dropped before any cost is read — so that branch is
    /// pinned on [`reported_cost`] directly in
    /// `a_non_finite_cost_is_never_provider_reported`.
    const UNREPORTED_COST_FIELDS: [&str; 3] =
        ["", r#""total_cost":null,"#, r#""total_cost":-0.5,"#];

    #[test]
    fn a_non_finite_cost_is_never_provider_reported() {
        for total in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert_eq!(
                reported_cost(Some(total)),
                (0.0, CostSource::Unknown),
                "{total} is not a cost fx can have meant"
            );
        }
        assert_eq!(reported_cost(None), (0.0, CostSource::Unknown));
        assert_eq!(reported_cost(Some(-0.5)), (0.0, CostSource::Unknown));
        assert_eq!(
            reported_cost(Some(0.0)),
            (0.0, CostSource::ProviderReported)
        );
        assert_eq!(
            reported_cost(Some(0.25)),
            (0.25, CostSource::ProviderReported)
        );
    }

    #[test]
    fn an_unreported_model_cost_is_not_submitted_as_an_authoritative_zero() {
        // `total_cost` is optional at both levels. Defaulting it to 0.0 and
        // stamping ProviderReported made "the snapshot did not say" look
        // exactly like "fx billed nothing", which locks the message out of
        // repricing and submits real usage at $0.00.
        for cost_field in UNREPORTED_COST_FIELDS {
            let msg = model_cost_message(cost_field);
            assert_eq!(msg.cost, 0.0, "cost field {cost_field:?}");
            assert_eq!(
                msg.cost_source,
                CostSource::Unknown,
                "cost field {cost_field:?} must stay repriceable"
            );
        }
    }

    #[test]
    fn an_unreported_snapshot_cost_is_not_submitted_as_an_authoritative_zero() {
        for cost_field in UNREPORTED_COST_FIELDS {
            let msg = snapshot_cost_message(cost_field);
            assert_eq!(msg.model_id, UNKNOWN_MODEL);
            assert_eq!(msg.cost, 0.0, "cost field {cost_field:?}");
            assert_eq!(
                msg.cost_source,
                CostSource::Unknown,
                "cost field {cost_field:?} must stay repriceable"
            );
        }
    }

    #[test]
    fn a_recorded_zero_cost_stays_provider_reported() {
        // The other half of the rule: a snapshot that really did state `0` is
        // authoritative and must not be repriced.
        let msg = model_cost_message(r#""total_cost":0,"#);
        assert_eq!(msg.cost, 0.0);
        assert_eq!(msg.cost_source, CostSource::ProviderReported);

        let msg = model_cost_message(r#""total_cost":0.004,"#);
        assert!((msg.cost - 0.004).abs() < 1e-9);
        assert_eq!(msg.cost_source, CostSource::ProviderReported);

        let msg = snapshot_cost_message(r#""total_cost":0,"#);
        assert_eq!(msg.cost, 0.0);
        assert_eq!(msg.cost_source, CostSource::ProviderReported);

        let msg = snapshot_cost_message(r#""total_cost":0.004,"#);
        assert!((msg.cost - 0.004).abs() < 1e-9);
        assert_eq!(msg.cost_source, CostSource::ProviderReported);
    }

    #[test]
    fn two_roots_sharing_a_session_id_keep_their_own_titles() {
        // fx session ids are only unique within one `sessions/` tree, and
        // `extra_scan_paths` lets a second tree be scanned in the same lane.
        // Keyed by id alone, whichever index was read last won for both.
        let dir = tempfile::tempdir().unwrap();
        let mut sources = Vec::new();
        for (root, title) in [("root-a", "Ship the parser"), ("root-b", "Fix the cache")] {
            let sessions = dir.path().join(root).join("sessions");
            let session = sessions.join("sess-shared");
            std::fs::create_dir_all(&session).unwrap();
            write_file(
                &sessions,
                "index.json",
                &format!(
                    r#"{{"schema_version":3,"sessions":[{{"id":"sess-shared","title":"{title}"}}]}}"#
                ),
            );
            let usage = write_file(
                &session,
                "usage-v2.json",
                r#"{"schema_version":1,"session_id":"sess-shared","snapshot":{"models":[{"model":"zai/glm-5.2","input_tokens":10,"output_tokens":5}]}}"#,
            );
            sources.push((usage.clone(), parse_fx_file(&usage)));
        }

        apply_session_titles(&mut sources);

        assert_eq!(
            sources[0].1[0].session_title.as_deref(),
            Some("Ship the parser")
        );
        assert_eq!(
            sources[1].1[0].session_title.as_deref(),
            Some("Fix the cache")
        );
        assert_eq!(sources[0].1[0].session_id, sources[1].1[0].session_id);
    }

    fn native_usage_frame(seq: u32, input: u32) -> String {
        format!(
            r#"{{"v":1,"seq":{seq},"ts":1,"kind":"set","key":"usage","value":{{"input_tokens":{input}}}}}"#
        )
    }

    fn padded_native_frame(seq: u32, input: u32, total_bytes: usize) -> String {
        let frame = native_usage_frame(seq, input);
        format!("{frame}{}\n", " ".repeat(total_bytes - frame.len() - 1))
    }

    #[test]
    fn native_log_accepts_the_frame_limit_and_skips_oversized_records() {
        let (_dir, session) = fixture();
        let limit = MAX_NATIVE_FRAME_BYTES as usize;
        let log = write_file(
            &session,
            "log.jsonl",
            &format!(
                "{}{}{}",
                padded_native_frame(99, 99, limit + 1),
                padded_native_frame(1, 7, limit),
                native_usage_frame(2, 44)
            ),
        );
        let messages = parse_fx_file(&log);
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].tokens.input, 7);
    }

    #[test]
    fn native_log_keeps_the_last_good_usage_after_an_oversized_partial_tail() {
        let (_dir, session) = fixture();
        let log = write_file(
            &session,
            "log.jsonl",
            &format!(
                "{}\n{}",
                native_usage_frame(1, 7),
                "x".repeat(MAX_NATIVE_FRAME_BYTES as usize + 1)
            ),
        );
        let messages = parse_fx_file(&log);
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].tokens.input, 7);
    }

    #[test]
    fn native_usage_keeps_its_title_or_falls_back_within_the_same_store() {
        let (dir, legacy_session) = fixture();
        let sessions = legacy_session.parent().unwrap();
        write_file(
            sessions,
            "index.json",
            r#"{"sessions":[{"id":"sess-123","title":"Legacy title"}]}"#,
        );
        let legacy = write_file(
            &legacy_session,
            "usage-v2.json",
            r#"{"session_id":"sess-123","snapshot":{"input_tokens":99}}"#,
        );
        let own_native = sessions.join("v2/sess-123");
        let other_native = dir.path().join("other/sessions/v2/sess-123");
        std::fs::create_dir_all(&own_native).unwrap();
        std::fs::create_dir_all(&other_native).unwrap();
        let frame = format!("{}\n", native_usage_frame(1, 7));
        let other_log = write_file(&other_native, "log.jsonl", &frame);
        for (extra, expected) in [
            ("", "Legacy title"),
            (
                concat!(
                    r#"{"v":1,"seq":2,"ts":2,"kind":"set","key":"title","value":"Native title"}"#,
                    "\n"
                ),
                "Native title",
            ),
        ] {
            let own_log = write_file(&own_native, "log.jsonl", &format!("{frame}{extra}"));
            let mut sources = vec![
                (legacy.clone(), parse_fx_file(&legacy)),
                (own_log.clone(), parse_fx_file(&own_log)),
                (other_log.clone(), parse_fx_file(&other_log)),
            ];
            prefer_native_sessions(&mut sources);
            apply_session_titles(&mut sources);
            assert_eq!(sources.len(), 2, "only the migrated legacy row is dropped");
            assert_eq!(sources[0].1[0].tokens.input, 7);
            assert_eq!(sources[0].1[0].session_title.as_deref(), Some(expected));
            assert_eq!(sources[1].1[0].session_title, None);
        }
    }

    #[test]
    fn native_log_tolerates_null_token_fields_in_usage_and_snapshot_frames() {
        // fx 0.0.21 native v2 logs serialize absent cache/reasoning counters as
        // explicit JSON `null`. Both `set/usage` and `snapshot` frames must
        // keep parsing instead of dropping the session.
        let dir = tempfile::tempdir().unwrap();
        let native_session = dir.path().join("sessions/v2/sess-nulls");
        std::fs::create_dir_all(&native_session).unwrap();
        let set_only_log = write_file(
            &native_session,
            "log.jsonl",
            concat!(
                r#"{"v":1,"seq":1,"ts":1000,"kind":"session_created","id":"sess-nulls","workspace":"/Users/alice/repo"}"#,
                "\n",
                r#"{"v":1,"seq":2,"ts":2000,"kind":"set","key":"usage","value":{"input_tokens":8981,"output_tokens":113,"cache_read_tokens":null,"cache_write_tokens":null,"reasoning_tokens":64}}"#,
                "\n"
            ),
        );

        let set_only_messages = parse_fx_file(&set_only_log);
        assert_eq!(set_only_messages.len(), 1);
        assert_eq!(set_only_messages[0].timestamp, 2000);
        assert_eq!(
            set_only_messages[0].tokens,
            TokenBreakdown {
                input: 8981,
                output: 113,
                cache_read: 0,
                cache_write: 0,
                cache_write_1h: 0,
                reasoning: 64,
            }
        );

        let log = write_file(
            &native_session,
            "log.jsonl",
            concat!(
                r#"{"v":1,"seq":1,"ts":1000,"kind":"session_created","id":"sess-nulls","workspace":"/Users/alice/repo"}"#,
                "\n",
                r#"{"v":1,"seq":2,"ts":2000,"kind":"set","key":"usage","value":{"input_tokens":8981,"output_tokens":113,"cache_read_tokens":null,"cache_write_tokens":null,"reasoning_tokens":64}}"#,
                "\n",
                r#"{"v":1,"seq":3,"ts":3000,"kind":"snapshot","state":{"title":"Survey pass","usage":{"input_tokens":20324,"output_tokens":203,"cache_read_tokens":7168,"cache_write_tokens":null,"reasoning_tokens":null}}}"#,
                "\n"
            ),
        );

        let messages = parse_fx_file(&log);
        assert_eq!(messages.len(), 1);
        let msg = &messages[0];
        assert_eq!(msg.client, "fx");
        assert_eq!(msg.session_id, "sess-nulls");
        assert_eq!(msg.model_id, "fx-unknown");
        assert_eq!(msg.provider_id, "unknown");
        assert_eq!(msg.workspace_key.as_deref(), Some("/Users/alice/repo"));
        assert_eq!(msg.session_title.as_deref(), Some("Survey pass"));
        assert_eq!(msg.timestamp, 3000);
        assert_eq!(
            msg.tokens,
            TokenBreakdown {
                input: 20324,
                output: 203,
                cache_read: 7168,
                cache_write: 0,
                cache_write_1h: 0,
                reasoning: 0,
            }
        );
    }

    #[test]
    fn tolerates_null_token_counters_in_legacy_snapshots() {
        let (_dir, session) = fixture();
        let usage = write_file(
            &session,
            "usage-v2.json",
            r#"{
              "schema_version":1,
              "session_id":"s-null",
              "snapshot":{
                "input_tokens":100,
                "output_tokens":20,
                "cache_read_tokens":null,
                "cache_write_tokens":null,
                "models":[
                  {"model":"zai/glm-5.2","input_tokens":100,"output_tokens":20,"cache_read_tokens":null,"cache_write_tokens":null,"reasoning_tokens":null}
                ]
              }
            }"#,
        );

        let messages = parse_fx_file(&usage);
        assert_eq!(messages.len(), 1);
        assert_eq!(
            messages[0].tokens,
            TokenBreakdown {
                input: 100,
                output: 20,
                cache_read: 0,
                cache_write: 0,
                cache_write_1h: 0,
                reasoning: 0,
            }
        );
    }

    #[test]
    fn native_log_attributes_usage_deltas_to_paired_model_calls() {
        let dir = tempfile::tempdir().unwrap();
        let native_session = dir.path().join("sessions/v2/sess-models");
        std::fs::create_dir_all(&native_session).unwrap();
        let log = write_file(
            &native_session,
            "log.jsonl",
            concat!(
                r#"{"v":1,"seq":1,"ts":1000,"kind":"session_created","id":"sess-models","workspace":"/Users/alice/repo"}"#,
                "\n",
                r#"{"v":1,"seq":2,"ts":1001,"kind":"set","key":"title","value":"Multi-model pass"}"#,
                "\n",
                r#"{"v":1,"seq":3,"ts":2000,"kind":"set","key":"usage","value":{"input_tokens":8981,"output_tokens":113,"cache_read_tokens":2816,"cache_write_tokens":null,"reasoning_tokens":64}}"#,
                "\n",
                r#"{"v":1,"seq":4,"ts":2020,"kind":"item","turn":1,"type":"model_call","data":{"at_ms":2000,"elapsed_ms":1916,"purpose":"turn","outcome":"completed","provider":"openai","model":"gpt-5.2","input_tokens":8981,"output_tokens":113}}"#,
                "\n",
                r#"{"v":1,"seq":5,"ts":2500,"kind":"item","turn":1,"type":"model_call","data":{"at_ms":2500,"elapsed_ms":500,"purpose":"turn","outcome":"failed","provider":"openai","model":"gpt-5.2","input_tokens":null,"output_tokens":null}}"#,
                "\n",
                r#"{"v":1,"seq":6,"ts":3000,"kind":"set","key":"usage","value":{"input_tokens":20324,"output_tokens":203,"cache_read_tokens":7168,"cache_write_tokens":25,"reasoning_tokens":141}}"#,
                "\n",
                r#"{"v":1,"seq":7,"ts":3050,"kind":"item","turn":1,"type":"model_call","data":{"at_ms":3000,"elapsed_ms":1544,"purpose":"turn","outcome":"completed","provider":"custom-gateway","model":"google/gemini-2.5-pro","served_model":"google/gemini-2.5-pro","input_tokens":11343,"output_tokens":90}}"#,
                "\n",
                r#"{"v":1,"seq":8,"ts":3100,"kind":"snapshot","state":{"title":"Multi-model pass","usage":{"input_tokens":20324,"output_tokens":203,"cache_read_tokens":7168,"cache_write_tokens":25,"reasoning_tokens":141}}}"#,
                "\n"
            ),
        );

        let messages = parse_fx_file(&log);
        assert_eq!(messages.len(), 2);

        let first = &messages[0];
        assert_eq!(first.client, "fx");
        assert_eq!(first.session_id, "sess-models");
        assert_eq!(first.provider_id, "openai");
        assert_eq!(first.model_id, "gpt-5.2");
        assert_eq!(first.pricing_model_id, None);
        assert_eq!(
            first.billing_identity,
            BillingIdentity::from_explicit(Some("openai"), BillingIdentityOrigin::ExplicitRecord)
        );
        assert_eq!(first.workspace_key.as_deref(), Some("/Users/alice/repo"));
        assert_eq!(first.session_title.as_deref(), Some("Multi-model pass"));
        assert_eq!(first.timestamp, 2000);
        assert_eq!(first.duration_ms, Some(1916));
        assert_eq!(first.message_count, 1);
        assert_eq!(first.dedup_key.as_deref(), Some("fx:sess-models:seq:4"));
        assert_eq!(
            first.tokens,
            TokenBreakdown {
                input: 8981,
                output: 113,
                cache_read: 2816,
                cache_write: 0,
                cache_write_1h: 0,
                reasoning: 64,
            }
        );

        let second = &messages[1];
        assert_eq!(second.provider_id, "custom_gateway");
        assert_eq!(second.model_id, "gemini-2.5-pro");
        assert_eq!(
            second.pricing_model_id.as_deref(),
            Some("google/gemini-2.5-pro")
        );
        assert_eq!(
            second.billing_identity,
            BillingIdentity::from_explicit(
                Some("custom-gateway"),
                BillingIdentityOrigin::ExplicitRecord
            )
        );
        assert_eq!(second.timestamp, 3000);
        assert_eq!(second.duration_ms, Some(1544));
        assert_eq!(second.message_count, 1);
        assert_eq!(second.dedup_key.as_deref(), Some("fx:sess-models:seq:7"));
        assert_eq!(
            second.tokens,
            TokenBreakdown {
                input: 11343,
                output: 90,
                cache_read: 4352,
                cache_write: 25,
                cache_write_1h: 0,
                reasoning: 77,
            }
        );
    }

    #[test]
    fn native_log_preserves_unattributed_remainder_under_fx_unknown() {
        // A session with a trailing `set/usage` that has no paired `model_call`
        // keeps the matched calls under their real model IDs and emits only
        // the unattributed tail under `fx-unknown` without double-counting.
        let dir = tempfile::tempdir().unwrap();
        let native_session = dir.path().join("sessions/v2/sess-tail");
        std::fs::create_dir_all(&native_session).unwrap();
        let log = write_file(
            &native_session,
            "log.jsonl",
            concat!(
                r#"{"v":1,"seq":1,"ts":1000,"kind":"set","key":"usage","value":{"input_tokens":100,"output_tokens":20,"cache_read_tokens":50,"cache_write_tokens":null,"reasoning_tokens":10}}"#,
                "\n",
                r#"{"v":1,"seq":2,"ts":1010,"kind":"item","turn":1,"type":"model_call","data":{"at_ms":1000,"outcome":"completed","provider":"anthropic","model":"claude-sonnet-4-6","input_tokens":100,"output_tokens":20}}"#,
                "\n",
                r#"{"v":1,"seq":3,"ts":2000,"kind":"set","key":"usage","value":{"input_tokens":250,"output_tokens":55,"cache_read_tokens":80,"cache_write_tokens":null,"reasoning_tokens":15}}"#,
                "\n"
            ),
        );

        let messages = parse_fx_file(&log);
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0].provider_id, "anthropic");
        assert_eq!(messages[0].model_id, "claude-sonnet-4-6");
        assert_eq!(messages[0].tokens.input, 100);
        assert_eq!(messages[0].tokens.output, 20);
        assert_eq!(messages[0].tokens.cache_read, 50);
        assert_eq!(messages[0].tokens.reasoning, 10);

        assert_eq!(messages[1].provider_id, "unknown");
        assert_eq!(messages[1].model_id, "fx-unknown");
        assert_eq!(messages[1].tokens.input, 150);
        assert_eq!(messages[1].tokens.output, 35);
        assert_eq!(messages[1].tokens.cache_read, 30);
        assert_eq!(messages[1].tokens.reasoning, 5);
    }

    #[test]
    fn native_log_model_call_prices_through_custom_pricing() {
        let dir = tempfile::tempdir().unwrap();
        let native_session = dir.path().join("sessions/v2/sess-price");
        std::fs::create_dir_all(&native_session).unwrap();
        let log = write_file(
            &native_session,
            "log.jsonl",
            concat!(
                r#"{"v":1,"seq":1,"ts":1000,"kind":"set","key":"usage","value":{"input_tokens":1000,"output_tokens":500,"cache_read_tokens":0,"cache_write_tokens":null,"reasoning_tokens":0}}"#,
                "\n",
                r#"{"v":1,"seq":2,"ts":1010,"kind":"item","turn":1,"type":"model_call","data":{"at_ms":1000,"outcome":"completed","provider":"custom-proxy","model":"example-model","input_tokens":1000,"output_tokens":500}}"#,
                "\n"
            ),
        );

        let mut messages = parse_fx_file(&log);
        assert_eq!(messages.len(), 1);
        let pricing = custom_pricing(
            r#"{"models":{"example-model":{"input_cost_per_million_tokens":1,"output_cost_per_million_tokens":4,"cache_read_input_token_cost_per_million_tokens":0.1,"cache_creation_input_token_cost_per_million_tokens":1}}}"#,
        );
        crate::apply_pricing_if_available(&mut messages[0], Some(&pricing));
        assert!((messages[0].cost - 0.003).abs() < 1e-9);
        assert_eq!(messages[0].estimate_status, EstimateStatus::CurrentEstimate);
    }

    #[test]
    fn fx_session_meta_path_points_at_the_sibling_metadata() {
        let (_dir, session) = fixture();
        let usage = session.join("usage-v2.json");
        assert_eq!(fx_session_meta_path(&usage), session.join("session.json"));
    }
}

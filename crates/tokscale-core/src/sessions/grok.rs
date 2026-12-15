//! Grok Build session parser.
//!
//! Grok Build writes JSON-RPC session updates under
//! `~/.grok/sessions/<urlencoded-workspace>/<session-id>/updates.jsonl`,
//! agent-host session usage snapshots under
//! `~/.grok/agent-host/sessions/<session-id>/usage.json` (with sibling
//! `meta.json`), and per-inference token breakdowns to
//! `~/.grok/logs/unified.jsonl`.
//! Session rollups also land in sibling `signals.json` (including
//! `totalTokensBeforeCompaction` and `contextTokensUsed`). Legacy update logs
//! expose cumulative `totalTokens` counters without a stable input/output
//! split, so this parser records per-turn positive total-token deltas as input
//! tokens and reconciles any remaining `signals.json` total so compacted
//! sessions are not under-counted.

use super::utils::{
    back_anchor_timestamp, extract_i64, extract_string, file_modified_timestamp_ms, lossy_lines,
    parse_timestamp_value, read_file_or_none,
};
use super::{normalize_workspace_key, workspace_label_from_key, UnifiedMessage};
use crate::TokenBreakdown;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

const CLIENT_ID: &str = "grok";
const PROVIDER_ID: &str = "xai";
const UNKNOWN_MODEL: &str = "grok-unknown";
const UNIFIED_LOG_DEDUP_PREFIX: &str = "grok-unified:";
const AGENT_HOST_USAGE_DEDUP_PREFIX: &str = "grok-agent-host:";

type UnifiedGeneration = u64;
type UnifiedProcessKey = (i64, UnifiedGeneration);
type UnifiedProcessSessionKey = (i64, UnifiedGeneration, String);
type UnifiedSessionTree = Vec<(PathBuf, Vec<PathBuf>)>;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct UnifiedChildScope {
    pid: i64,
    generation: UnifiedGeneration,
    session_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum UnifiedModelEvidence {
    Unique(String),
    Conflict,
}

#[derive(Debug, Default)]
struct UnifiedChildEvidence {
    known_scopes: HashSet<UnifiedChildScope>,
    child_models: HashMap<UnifiedChildScope, UnifiedModelEvidence>,
    terminal_scopes: HashSet<UnifiedChildScope>,
    terminal_models: HashMap<UnifiedChildScope, UnifiedModelEvidence>,
    child_session_ids: HashSet<String>,
}

fn authoritative_model(value: Option<&Value>) -> Option<String> {
    extract_string(value).and_then(|model| {
        let model = model.trim();
        (!model.is_empty() && model != UNKNOWN_MODEL).then(|| model.to_string())
    })
}

fn record_model_evidence(
    evidence: &mut HashMap<UnifiedChildScope, UnifiedModelEvidence>,
    scope: &UnifiedChildScope,
    model: String,
) {
    match evidence.entry(scope.clone()) {
        std::collections::hash_map::Entry::Vacant(entry) => {
            entry.insert(UnifiedModelEvidence::Unique(model));
        }
        std::collections::hash_map::Entry::Occupied(mut entry) => match entry.get() {
            UnifiedModelEvidence::Unique(existing) if existing == &model => {}
            UnifiedModelEvidence::Unique(_) | UnifiedModelEvidence::Conflict => {
                entry.insert(UnifiedModelEvidence::Conflict);
            }
        },
    }
}

fn current_unified_generation(
    generations: &mut HashMap<i64, UnifiedGeneration>,
    pid: i64,
) -> UnifiedGeneration {
    *generations.entry(pid).or_insert(0)
}

fn advance_unified_generation(generations: &mut HashMap<i64, UnifiedGeneration>, pid: i64) {
    let generation = generations.entry(pid).or_insert(0);
    *generation = generation.saturating_add(1);
}

fn unified_subagent_id(value: &Value) -> Option<String> {
    extract_string(value.get("ctx")?.get("subagent_id")).filter(|id| !id.trim().is_empty())
}

fn unified_child_scope(
    value: &Value,
    generations: &mut HashMap<i64, UnifiedGeneration>,
) -> Option<UnifiedChildScope> {
    let pid = required_non_negative_i64(value.get("pid"))?;
    Some(UnifiedChildScope {
        pid,
        generation: current_unified_generation(generations, pid),
        session_id: unified_subagent_id(value)?,
    })
}

fn unified_spawn_model(value: &Value) -> Option<String> {
    let context = value.get("ctx")?;
    authoritative_model(context.get("effective_model"))
        .or_else(|| authoritative_model(context.get("effective_model_raw")))
}

fn unified_terminal_model(value: &Value) -> Option<String> {
    authoritative_model(value.get("ctx")?.get("effective_model"))
}

fn unique_child_model<'a>(
    evidence: &'a UnifiedChildEvidence,
    scope: &UnifiedChildScope,
) -> Option<&'a str> {
    let UnifiedModelEvidence::Unique(model) = evidence.child_models.get(scope)? else {
        return None;
    };
    Some(model)
}

fn unique_terminal_model<'a>(
    evidence: &'a UnifiedChildEvidence,
    scope: &UnifiedChildScope,
) -> Option<&'a str> {
    if !evidence.terminal_scopes.contains(scope) {
        return None;
    }
    let UnifiedModelEvidence::Unique(terminal_model) = evidence.terminal_models.get(scope)? else {
        return None;
    };
    let child_model = unique_child_model(evidence, scope)?;
    (terminal_model == child_model).then_some(child_model)
}

fn has_conflicting_child_evidence(
    evidence: &UnifiedChildEvidence,
    scope: &UnifiedChildScope,
) -> bool {
    matches!(
        evidence.child_models.get(scope),
        Some(UnifiedModelEvidence::Conflict)
    ) || matches!(
        evidence.terminal_models.get(scope),
        Some(UnifiedModelEvidence::Conflict)
    )
}

#[derive(Debug, Clone)]
struct GrokMetadata {
    session_id: String,
    model_id: Option<String>,
    timestamp: i64,
    workspace_key: Option<String>,
    workspace_label: Option<String>,
}

#[derive(Debug, Clone)]
struct ActiveTurn {
    baseline_total: i64,
    max_total: i64,
    timestamp: i64,
    model_id: String,
    turn_index: usize,
}

#[derive(Debug, Clone)]
struct GrokUsage {
    tokens: TokenBreakdown,
    model_calls: i64,
    cost_usd_ticks: Option<i64>,
}

impl GrokUsage {
    fn from_update(value: &Value) -> Option<Self> {
        if let Some(update_kind) =
            get_path(value, &["params", "update", "sessionUpdate"]).and_then(Value::as_str)
        {
            if update_kind != "turn_completed" {
                return None;
            }
        }
        let usage = get_path(value, &["params", "update", "usage"])?;
        Self::from_usage_object(usage, get_path(value, &["params", "update"]))
    }

    fn from_usage_object(usage: &Value, container: Option<&Value>) -> Option<Self> {
        let raw_input = usage_value(usage, &["inputTokens", "input_tokens", "promptTokens"]);
        let raw_output = usage_value(
            usage,
            &["outputTokens", "output_tokens", "completionTokens"],
        );
        let cache_read = usage_value(
            usage,
            &[
                "cachedReadTokens",
                "cacheReadTokens",
                "cache_read_input_tokens",
            ],
        );
        let cache_write = usage_value(
            usage,
            &[
                "cachedWriteTokens",
                "cacheWriteTokens",
                "cacheCreationTokens",
                "cache_creation_input_tokens",
            ],
        );
        let reasoning = usage_value(
            usage,
            &["reasoningTokens", "thoughtTokens", "thinkingTokens"],
        );
        let reported_total = usage
            .get("totalTokens")
            .or_else(|| usage.get("total_tokens"))
            .and_then(|value| extract_i64(Some(value)))
            .map(|value| value.max(0));
        let cost_usd_ticks = extract_cost_usd_ticks(usage, container);
        let model_calls = extract_model_calls(usage);

        // Grok's `inputTokens` includes the `cachedReadTokens` subset, and its
        // `outputTokens` includes the `reasoningTokens` subset. The reported
        // total is input + output, so split those overlaps before handing the
        // values to TokenBreakdown, whose buckets are additive.
        let inclusive_total = raw_input.saturating_add(raw_output);
        // The surrounding Grok usage contract treats input/output as inclusive
        // buckets even when the optional aggregate total is absent. Do not
        // require the redundant total field before removing the nested cache
        // and reasoning buckets.
        let reported_total_is_inclusive =
            reported_total.is_none() || reported_total == Some(inclusive_total);
        let (input, output, cache_read, reasoning) = if reported_total_is_inclusive {
            // An inconsistent subset cannot add tokens beyond its parent total.
            let cache_read = cache_read.min(raw_input);
            let reasoning = reasoning.min(raw_output);
            (
                raw_input - cache_read,
                raw_output - reasoning,
                cache_read,
                reasoning,
            )
        } else {
            (raw_input, raw_output, cache_read, reasoning)
        };
        if input == 0 && output == 0 && cache_read == 0 && cache_write == 0 && reasoning == 0 {
            // A zero-token completion cannot replace a token-bearing fallback.
            return None;
        }

        Some(Self {
            tokens: TokenBreakdown {
                input,
                output,
                cache_read,
                cache_write,
                cache_write_1h: 0,
                reasoning,
            },
            model_calls,
            cost_usd_ticks,
        })
    }
}

fn extract_ticks_i64(value: Option<&Value>) -> Option<i64> {
    value.and_then(|val| {
        val.as_i64()
            .or_else(|| val.as_u64().and_then(|v| i64::try_from(v).ok()))
            .or_else(|| {
                val.as_f64()
                    .filter(|f| f.is_finite() && *f >= 0.0)
                    .map(|f| f.round() as i64)
            })
            .or_else(|| val.as_str().and_then(|s| s.parse::<i64>().ok()))
    })
}

fn usage_keys_opt_ticks(value: &Value, keys: &[&str]) -> Option<i64> {
    keys.iter()
        .find_map(|key| extract_ticks_i64(value.get(*key)))
        // Current Grok Build omits zero, missing, and scrubbed costs. Treat an
        // explicit zero from older or malformed records as unknown too.
        .filter(|&val| val > 0)
}

fn usage_has_untrustworthy_cost(value: &Value) -> bool {
    [
        "costIsPartial",
        "cost_is_partial",
        "usageIsIncomplete",
        "usage_is_incomplete",
    ]
    .iter()
    .any(|key| value.get(*key).and_then(Value::as_bool) == Some(true))
}

fn model_usage_has_untrustworthy_cost(value: &Value) -> bool {
    value
        .get("modelUsage")
        .and_then(Value::as_object)
        .is_some_and(|models| models.values().any(usage_has_untrustworthy_cost))
}

fn extract_cost_usd_ticks(usage: &Value, update: Option<&Value>) -> Option<i64> {
    const TICK_KEYS: &[&str] = &[
        "costUsdTicks",
        "cost_usd_ticks",
        "costInUsdTicks",
        "cost_in_usd_ticks",
    ];

    // Grok Build's wire contract says costs are authoritative only when the
    // usage is complete and the bill is not partial. Fail closed for historical
    // records that still carry ticks beside either flag.
    if usage_has_untrustworthy_cost(usage) || update.is_some_and(usage_has_untrustworthy_cost) {
        return None;
    }

    if let Some(ticks) = usage_keys_opt_ticks(usage, TICK_KEYS) {
        return Some(ticks);
    }

    if let Some(models) = usage.get("modelUsage").and_then(Value::as_object) {
        if !models.is_empty() {
            if models.values().any(usage_has_untrustworthy_cost) {
                return None;
            }
            // A partial sum is not the turn's bill. Accept the per-model fallback
            // only when every model row carries a trustworthy cost.
            let total_ticks = models.values().try_fold(0i64, |total, model_entry| {
                usage_keys_opt_ticks(model_entry, TICK_KEYS)
                    .and_then(|ticks| total.checked_add(ticks))
            });
            return total_ticks;
        }
    }

    update.and_then(|update| usage_keys_opt_ticks(update, TICK_KEYS))
}

const MODEL_CALL_KEYS: &[&str] = &["modelCalls", "model_calls", "modelCallCount"];

fn extract_direct_model_calls(usage: &Value) -> Option<i64> {
    MODEL_CALL_KEYS
        .iter()
        .find_map(|key| extract_i64(usage.get(*key)))
        .filter(|calls| *calls > 0)
}

fn extract_explicit_model_calls(usage: &Value) -> Option<i64> {
    if let Some(direct) = extract_direct_model_calls(usage) {
        return Some(direct);
    }

    if let Some(models) = usage.get("modelUsage").and_then(Value::as_object) {
        if !models.is_empty() {
            // Like cost, a partial sum is not the aggregate's call count. Require
            // every model row and reject overflow instead of saturating to a large
            // value that would distort pricing and displayed request totals.
            let sum = models.values().try_fold(0i64, |total, entry| {
                extract_direct_model_calls(entry).and_then(|calls| total.checked_add(calls))
            });
            if let Some(sum) = sum.filter(|sum| *sum > 0) {
                return Some(sum);
            }
        }
    }

    None
}

fn extract_model_calls(usage: &Value) -> i64 {
    extract_explicit_model_calls(usage).unwrap_or(1)
}

fn extract_prompt_id(value: &Value) -> Option<String> {
    [
        &["params", "update", "promptId"][..],
        &["params", "update", "prompt_id"][..],
        &["params", "_meta", "promptId"][..],
        &["params", "_meta", "prompt_id"][..],
    ]
    .into_iter()
    .find_map(|path| get_path(value, path).and_then(|value| extract_string(Some(value))))
    .filter(|id| !id.trim().is_empty())
}

fn merge_usage_retransmission(existing: &mut UnifiedMessage, candidate: UnifiedMessage) {
    let existing_has_cost = existing.has_authoritative_cost();
    let existing_cost = existing.cost;
    let candidate_has_cost = candidate.has_authoritative_cost();

    if candidate.tokens.total() >= existing.tokens.total() {
        *existing = candidate;
        if existing_has_cost && !candidate_has_cost {
            existing.cost = existing_cost;
            existing.mark_provider_reported_cost();
        }
    } else if candidate_has_cost && !existing_has_cost {
        existing.cost = candidate.cost;
        existing.mark_provider_reported_cost();
    }
}

fn usage_value(value: &Value, keys: &[&str]) -> i64 {
    keys.iter()
        .find_map(|key| extract_i64(value.get(*key)))
        .unwrap_or(0)
        .max(0)
}

fn message_from_tokens(
    metadata: &GrokMetadata,
    model_id: String,
    timestamp: i64,
    tokens: TokenBreakdown,
    dedup_key: String,
    is_turn_start: bool,
) -> UnifiedMessage {
    let mut message = UnifiedMessage::new_with_dedup(
        CLIENT_ID,
        if model_id.trim().is_empty() {
            UNKNOWN_MODEL.to_string()
        } else {
            model_id
        },
        PROVIDER_ID,
        metadata.session_id.clone(),
        timestamp,
        tokens,
        0.0,
        Some(dedup_key),
    );
    message.set_workspace(
        metadata.workspace_key.clone(),
        metadata.workspace_label.clone(),
    );
    message.is_turn_start = is_turn_start;
    message
}

impl ActiveTurn {
    fn new(baseline_total: i64, timestamp: i64, model_id: String, turn_index: usize) -> Self {
        Self {
            baseline_total,
            max_total: baseline_total,
            timestamp,
            model_id,
            turn_index,
        }
    }

    fn observe_total(&mut self, total: i64, timestamp: i64) {
        if total > self.max_total {
            self.max_total = total;
            self.timestamp = timestamp;
        }
    }

    fn into_message(self, metadata: &GrokMetadata) -> Option<UnifiedMessage> {
        let token_delta = self.max_total.saturating_sub(self.baseline_total);
        if token_delta <= 0 {
            return None;
        }

        let model_id = if self.model_id.trim().is_empty() {
            UNKNOWN_MODEL.to_string()
        } else {
            self.model_id
        };

        Some(message_from_tokens(
            metadata,
            model_id,
            self.timestamp,
            TokenBreakdown {
                input: token_delta,
                output: 0,
                cache_read: 0,
                cache_write: 0,
                cache_write_1h: 0,
                reasoning: 0,
            },
            format!("grok:{}:{}", metadata.session_id, self.turn_index),
            true,
        ))
    }
}

pub fn parse_grok_updates_file(path: &Path) -> Vec<UnifiedMessage> {
    if path.file_name().and_then(|name| name.to_str()) != Some("updates.jsonl") {
        return Vec::new();
    }

    let metadata = read_metadata(path);
    let file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(_) => return Vec::new(),
    };

    let mut fallback_messages = Vec::new();
    let mut usage_messages = Vec::new();
    let mut current_model = metadata
        .model_id
        .clone()
        .unwrap_or_else(|| UNKNOWN_MODEL.to_string());
    let mut last_total: Option<i64> = None;
    let mut last_total_timestamp = metadata.timestamp;
    let mut active_turn: Option<ActiveTurn> = None;
    let mut turn_index = 0usize;
    let mut usage_index = 0usize;
    let mut usage_prompt_indices = HashMap::new();

    for line in lossy_lines(BufReader::new(file)) {
        if line.trim().is_empty() {
            continue;
        }

        let Ok(value) = serde_json::from_str::<Value>(&line) else {
            continue;
        };

        if let Some(model_id) = extract_model_id(&value) {
            current_model = model_id;
            if let Some(turn) = active_turn.as_mut() {
                if turn.model_id == UNKNOWN_MODEL {
                    turn.model_id = current_model.clone();
                }
            }
        }

        let timestamp = extract_timestamp_ms(&value).unwrap_or(metadata.timestamp);
        if is_user_message_chunk(&value) {
            if let Some(turn) = active_turn.take() {
                if let Some(message) = turn.into_message(&metadata) {
                    fallback_messages.push(message);
                }
            }

            active_turn = Some(ActiveTurn::new(
                last_total.unwrap_or(0),
                timestamp,
                current_model.clone(),
                turn_index,
            ));
            turn_index = turn_index.saturating_add(1);
        }

        if let Some(usage) = GrokUsage::from_update(&value) {
            let model_id = if current_model != UNKNOWN_MODEL {
                current_model.clone()
            } else {
                get_path(&value, &["params", "update", "usage", "modelUsage"])
                    .and_then(Value::as_object)
                    .and_then(|models| (models.len() == 1).then(|| models.keys().next().cloned()))
                    .flatten()
                    .or_else(|| metadata.model_id.clone())
                    .unwrap_or_else(|| UNKNOWN_MODEL.to_string())
            };
            let prompt_id = extract_prompt_id(&value);
            let event_id = get_path(&value, &["params", "_meta", "eventId"])
                .and_then(|value| extract_string(Some(value)))
                .unwrap_or_else(|| format!("turn-{usage_index}"));
            // Newer Grok rows carry a durable prompt ID. It survives
            // retransmission and lets a later, more complete turn replace an
            // earlier snapshot. Older rows fall back to their file position:
            // eventId is reused and is not a unique turn identity.
            let dedup_key = prompt_id.as_ref().map_or_else(
                || {
                    format!(
                        "grok:{}:usage:{usage_index}:{event_id}",
                        metadata.session_id
                    )
                },
                |prompt_id| format!("grok:{}:prompt:{prompt_id}", metadata.session_id),
            );
            let mut message = message_from_tokens(
                &metadata,
                model_id,
                timestamp,
                usage.tokens,
                dedup_key,
                true,
            );
            if usage.model_calls > 0 {
                message.message_count = usage.model_calls.clamp(1, i64::from(i32::MAX)) as i32;
            }
            if let Some(ticks) = usage.cost_usd_ticks {
                message.cost = (ticks as f64) * 1e-10;
                message.mark_provider_reported_cost();
            }
            if let Some(prompt_id) = prompt_id {
                if let Some(index) = usage_prompt_indices.get(&prompt_id).copied() {
                    merge_usage_retransmission(&mut usage_messages[index], message);
                } else {
                    usage_prompt_indices.insert(prompt_id, usage_messages.len());
                    usage_messages.push(message);
                }
            } else {
                usage_messages.push(message);
            }
            usage_index = usage_index.saturating_add(1);
        }

        let Some(total_tokens) = extract_total_tokens(&value) else {
            continue;
        };
        if total_tokens < 0 {
            continue;
        }

        match last_total {
            Some(previous) if total_tokens < previous => {
                // Grok sometimes repeats or rewinds intermediate counters while
                // streaming tool updates. Treat cumulative totals as monotonic.
                continue;
            }
            Some(previous) if total_tokens == previous => {
                last_total_timestamp = timestamp;
            }
            Some(previous) => {
                if active_turn.is_none() {
                    active_turn = Some(ActiveTurn::new(
                        previous,
                        timestamp,
                        current_model.clone(),
                        turn_index,
                    ));
                    turn_index = turn_index.saturating_add(1);
                }
                if let Some(turn) = active_turn.as_mut() {
                    turn.observe_total(total_tokens, timestamp);
                }
                last_total_timestamp = timestamp;
                last_total = Some(total_tokens);
            }
            None => {
                if let Some(turn) = active_turn.as_mut() {
                    turn.observe_total(total_tokens, timestamp);
                }
                last_total_timestamp = timestamp;
                last_total = Some(total_tokens);
            }
        }
    }

    if let Some(turn) = active_turn {
        if let Some(message) = turn.into_message(&metadata) {
            fallback_messages.push(message);
        }
    }

    if fallback_messages.is_empty() && usage_messages.is_empty() {
        if let Some(total_tokens) = last_total.filter(|tokens| *tokens > 0) {
            let aggregate_turn = ActiveTurn {
                baseline_total: 0,
                max_total: total_tokens,
                timestamp: last_total_timestamp,
                model_id: current_model.clone(),
                turn_index: 0,
            };
            if let Some(message) = aggregate_turn.into_message(&metadata) {
                fallback_messages.push(message);
            }
        }
    }

    if usage_messages.is_empty() {
        append_signals_reconciliation(path, &metadata, &mut fallback_messages, &current_model);
        return fallback_messages;
    }

    // A usage record is emitted when a turn completes. Keep only cumulative
    // counter activity newer than the latest completed turn as a best-effort
    // representation of a currently running turn; older fallback messages are
    // the same work already covered by authoritative usage records.
    let latest_usage_timestamp = usage_messages
        .iter()
        .map(|message| message.timestamp)
        .max()
        .unwrap_or(0);
    usage_messages.extend(
        fallback_messages
            .into_iter()
            .filter(|message| message.timestamp > latest_usage_timestamp),
    );
    usage_messages
}

/// Parse Grok Build's append-only unified log. Each
/// `shell.turn.inference_done` record reports a prompt total that includes
/// cached prompt tokens and a completion total that includes reasoning tokens.
/// Store the non-overlapping component buckets so the breakdown remains
/// additive and the source totals are preserved.
pub fn parse_grok_unified_log_file(path: &Path) -> Vec<UnifiedMessage> {
    if path.file_name().and_then(|name| name.to_str()) != Some("unified.jsonl") {
        return Vec::new();
    }

    let mut file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(_) => return Vec::new(),
    };
    let prefix_len = file.metadata().map(|metadata| metadata.len()).unwrap_or(0);
    parse_grok_unified_log_snapshot(path, &mut file, prefix_len)
}

#[cfg(test)]
fn parse_grok_unified_log_file_with_prefix(path: &Path, prefix_len: u64) -> Vec<UnifiedMessage> {
    let mut file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(_) => return Vec::new(),
    };
    parse_grok_unified_log_snapshot(path, &mut file, prefix_len)
}

fn parse_grok_unified_log_snapshot(
    path: &Path,
    file: &mut std::fs::File,
    prefix_len: u64,
) -> Vec<UnifiedMessage> {
    let fallback_timestamp = file_modified_timestamp_ms(path);
    let evidence = collect_unified_child_evidence(file, prefix_len);
    if file.seek(SeekFrom::Start(0)).is_err() {
        return Vec::new();
    }

    let metadata_by_session = read_unified_session_metadata(path);
    let mut generations = HashMap::new();
    let mut fallback_model_by_pid: HashMap<UnifiedProcessKey, String> = HashMap::new();
    let mut model_by_pid_and_session: HashMap<UnifiedProcessSessionKey, String> = HashMap::new();
    let mut model_by_session = HashMap::new();
    let mut seen = HashSet::new();
    let mut messages = Vec::new();

    for line in lossy_lines(BufReader::new(file).take(prefix_len)) {
        if line.trim().is_empty() {
            continue;
        }

        let Ok(value) = serde_json::from_str::<Value>(&line) else {
            continue;
        };

        if let Some(pid) = unified_log_process_start_pid(&value) {
            // The unified log survives process restarts, so an OS-reused PID
            // must not inherit model authority from the previous process.
            advance_unified_generation(&mut generations, pid);
            continue;
        }

        let message_name = value.get("msg").and_then(Value::as_str);
        match message_name {
            Some("subagent read parent config (live)") => {
                if let Some((pid, model_id)) = unified_log_parent_model(&value) {
                    let generation = current_unified_generation(&mut generations, pid);
                    fallback_model_by_pid.insert((pid, generation), model_id);
                }
                continue;
            }
            Some("subagent model resolved") => {
                if let Some((pid, model_id)) = unified_log_parent_model(&value) {
                    let generation = current_unified_generation(&mut generations, pid);
                    fallback_model_by_pid.insert((pid, generation), model_id);
                    continue;
                }
            }
            Some("subagent spawn credentials") => {
                if let Some((pid, model_id)) = unified_log_parent_model(&value) {
                    let generation = current_unified_generation(&mut generations, pid);
                    fallback_model_by_pid.insert((pid, generation), model_id);
                }
                if let Some(scope) = unified_child_scope(&value, &mut generations) {
                    if let Some(model_id) = unified_spawn_model(&value) {
                        if unique_child_model(&evidence, &scope) == Some(model_id.as_str()) {
                            model_by_pid_and_session
                                .entry((scope.pid, scope.generation, scope.session_id))
                                .or_insert(model_id);
                        }
                    }
                }
                continue;
            }
            Some("subagent completed") | Some("subagent failed") => {
                if let Some(scope) = unified_child_scope(&value, &mut generations) {
                    if let Some(model_id) = unified_terminal_model(&value) {
                        if unique_terminal_model(&evidence, &scope) == Some(model_id.as_str()) {
                            // A terminal record is fallback evidence, never a
                            // rewrite of a model established by an earlier
                            // exact event.
                            model_by_pid_and_session
                                .entry((scope.pid, scope.generation, scope.session_id))
                                .or_insert(model_id);
                        }
                    }
                }
                continue;
            }
            _ => {}
        }

        if let Some((pid, session_id, model_id)) = unified_log_model_change(&value) {
            match (pid, session_id) {
                (Some(pid), Some(session_id)) => {
                    let generation = current_unified_generation(&mut generations, pid);
                    model_by_pid_and_session.insert((pid, generation, session_id), model_id);
                }
                (None, Some(session_id)) => {
                    model_by_pid_and_session.retain(|key, _| {
                        key.2 != session_id || evidence.child_session_ids.contains(&key.2)
                    });
                    model_by_session.insert(session_id, model_id);
                }
                (Some(pid), None) => {
                    let generation = current_unified_generation(&mut generations, pid);
                    fallback_model_by_pid.insert((pid, generation), model_id);
                }
                (None, None) => {}
            }
            continue;
        }

        if message_name != Some("shell.turn.inference_done") {
            continue;
        }

        let Some(session_id) =
            extract_string(value.get("sid")).filter(|session_id| !session_id.trim().is_empty())
        else {
            continue;
        };
        let Some(context) = value.get("ctx") else {
            continue;
        };
        let Some(prompt_tokens) = required_non_negative_i64(context.get("prompt_tokens")) else {
            continue;
        };
        let Some(completion_tokens) = required_non_negative_i64(context.get("completion_tokens"))
        else {
            continue;
        };
        let Some(mut cached_prompt_tokens) =
            optional_non_negative_i64(context.get("cached_prompt_tokens"))
        else {
            continue;
        };
        let Some(reasoning_tokens) = optional_non_negative_i64(context.get("reasoning_tokens"))
        else {
            continue;
        };
        cached_prompt_tokens = cached_prompt_tokens.min(prompt_tokens);

        let loop_index = match context.get("loop_index") {
            Some(value) => {
                let Some(loop_index) = required_non_negative_i64(Some(value)) else {
                    continue;
                };
                loop_index
            }
            None => 1,
        };
        let Some(pid) = optional_non_negative_i64(value.get("pid")) else {
            continue;
        };
        let recorded_timestamp = value.get("ts").and_then(parse_timestamp_value);
        let duration_ms = context
            .get("model_elapsed_ms")
            .and_then(Value::as_i64)
            .filter(|duration| *duration > 0)
            .filter(|duration| recorded_timestamp.is_some_and(|end| end > *duration));
        let end_timestamp = recorded_timestamp.unwrap_or(fallback_timestamp);
        // inference_done is a completion clock. Never back-date a file-mtime
        // fallback or manufacture a non-positive request start.
        let timestamp = duration_ms.map_or(end_timestamp, |duration| {
            back_anchor_timestamp(end_timestamp, duration)
        });
        let reasoning = reasoning_tokens.min(completion_tokens);
        let dedup_key = unified_log_dedup_key(&session_id, &value);
        if !seen.insert(dedup_key.clone()) {
            continue;
        }

        let metadata = metadata_by_session
            .get(&session_id)
            .cloned()
            .unwrap_or_else(|| fallback_unified_metadata(&session_id, fallback_timestamp));
        let generation = current_unified_generation(&mut generations, pid);
        let child_scope = value.get("pid").map(|_| UnifiedChildScope {
            pid,
            generation,
            session_id: session_id.clone(),
        });
        let known_scope = child_scope
            .as_ref()
            .is_some_and(|scope| evidence.known_scopes.contains(scope));
        let model_attribution_conflicted = child_scope
            .as_ref()
            .is_some_and(|scope| has_conflicting_child_evidence(&evidence, scope));
        let known_child_session = evidence.child_session_ids.contains(&session_id);
        let exact_model = model_by_pid_and_session
            .get(&(pid, generation, session_id.clone()))
            .cloned();
        let model_id = if model_attribution_conflicted {
            UNKNOWN_MODEL.to_string()
        } else if let Some(model_id) = exact_model {
            model_id
        } else if known_scope {
            child_scope
                .as_ref()
                .and_then(|scope| unique_terminal_model(&evidence, scope))
                .map(str::to_string)
                .unwrap_or_else(|| UNKNOWN_MODEL.to_string())
        } else if known_child_session {
            UNKNOWN_MODEL.to_string()
        } else {
            model_by_session
                .get(&session_id)
                .or_else(|| fallback_model_by_pid.get(&(pid, generation)))
                .cloned()
                .or_else(|| metadata.model_id.clone())
                .unwrap_or_else(|| UNKNOWN_MODEL.to_string())
        };
        let mut message = message_from_tokens(
            &metadata,
            model_id,
            timestamp,
            TokenBreakdown {
                input: prompt_tokens.saturating_sub(cached_prompt_tokens),
                output: completion_tokens.saturating_sub(reasoning),
                cache_read: cached_prompt_tokens,
                cache_write: 0,
                cache_write_1h: 0,
                reasoning,
            },
            dedup_key,
            loop_index == 1,
        );
        message.duration_ms = duration_ms;
        message.model_attribution_conflicted = model_attribution_conflicted;
        message.session_id = session_id.into();
        // Each unified-log row is one model request. User interaction turns
        // remain tracked separately by `is_turn_start`.
        message.message_count = 1;
        messages.push(message);
    }

    messages
}

fn collect_unified_child_evidence(
    file: &mut std::fs::File,
    prefix_len: u64,
) -> UnifiedChildEvidence {
    let mut evidence = UnifiedChildEvidence::default();
    let mut generations = HashMap::new();

    for line in lossy_lines(BufReader::new(file).take(prefix_len)) {
        if line.trim().is_empty() {
            continue;
        }
        let Ok(value) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if let Some(pid) = unified_log_process_start_pid(&value) {
            advance_unified_generation(&mut generations, pid);
            continue;
        }

        let message_name = value.get("msg").and_then(Value::as_str);
        let is_spawn = message_name == Some("subagent spawn credentials");
        let is_terminal = matches!(message_name, Some("subagent completed" | "subagent failed"));
        if !is_spawn && !is_terminal {
            continue;
        }
        let Some(subagent_id) = unified_subagent_id(&value) else {
            continue;
        };
        evidence.child_session_ids.insert(subagent_id);
        let Some(scope) = unified_child_scope(&value, &mut generations) else {
            continue;
        };
        evidence.known_scopes.insert(scope.clone());
        if is_terminal {
            evidence.terminal_scopes.insert(scope.clone());
        }

        let model_id = if is_spawn {
            unified_spawn_model(&value)
        } else {
            unified_terminal_model(&value)
        };
        let Some(model_id) = model_id else {
            continue;
        };
        record_model_evidence(&mut evidence.child_models, &scope, model_id.clone());
        if is_terminal {
            record_model_evidence(&mut evidence.terminal_models, &scope, model_id);
        }
    }

    evidence
}

/// Parse a Grok Build agent-host `usage.json` snapshot under
/// `~/.grok/agent-host/sessions/<session-id>/usage.json`, reading sibling
/// `meta.json` and `grok-session-model` for workspace and fallback metadata.
///
/// Legacy Grok 1.x session directories under `~/.grok/sessions/` also write a
/// companion `usage.json` beside `updates.jsonl` (often with `-build` model
/// IDs and rolled-up cancelled turns). Skip any `usage.json` that sits next to
/// `updates.jsonl` so `updates.jsonl` remains the sole source for legacy
/// sessions.
pub fn parse_grok_agent_host_usage_file(path: &Path) -> Vec<UnifiedMessage> {
    if path.file_name().and_then(|name| name.to_str()) != Some("usage.json") {
        return Vec::new();
    }
    if sibling(path, "updates.jsonl").is_some_and(|updates| updates.is_file()) {
        return Vec::new();
    }
    let Some(value) =
        read_file_or_none(path).and_then(|data| serde_json::from_slice::<Value>(&data).ok())
    else {
        return Vec::new();
    };
    let Some(root) = value.as_object() else {
        return Vec::new();
    };
    let turns = root.get("turns").and_then(Value::as_array);
    let session_obj = root.get("session").filter(|v| v.is_object());
    if turns.is_none() && session_obj.is_none() {
        return Vec::new();
    }

    let (metadata, explicit_updated_at) = read_agent_host_metadata(path, &value, session_obj);
    let session_model = session_obj
        .and_then(|session| agent_host_fallback_model(session, None))
        .or_else(|| metadata.model_id.clone());

    let root_untrustworthy_cost = usage_has_untrustworthy_cost(&value);
    let mut emitted: Vec<(UnifiedMessage, Option<i64>)> = Vec::new();
    let mut any_turn_untrustworthy_cost = root_untrustworthy_cost;
    let mut seen_turn_keys: HashSet<String> = HashSet::new();
    if let Some(turns) = turns {
        for (index, turn) in turns.iter().enumerate().filter(|(_, t)| t.is_object()) {
            if usage_has_untrustworthy_cost(turn) || model_usage_has_untrustworthy_cost(turn) {
                any_turn_untrustworthy_cost = true;
            }
            let completion_ts = first_timestamp_ms(
                turn,
                &["endedAt", "ended_at", "completedAt", "completed_at"],
            );
            let (timestamp, started_only) = match completion_ts {
                Some(ts) => (ts, false),
                None => match first_timestamp_ms(turn, &["startedAt", "started_at"]) {
                    Some(ts) => (ts, true),
                    None => (metadata.timestamp, false),
                },
            };
            let base_turn_key = first_non_empty_str(turn, &["turnId", "turn_id"])
                .map(|id| format!("id:{id}"))
                .or_else(|| {
                    first_non_negative_i64(turn, &["turnNumber", "turn_number"])
                        .map(|n| format!("num:{n}"))
                })
                .unwrap_or_else(|| format!("idx:{index}"));
            let turn_key = if seen_turn_keys.insert(base_turn_key.clone()) {
                base_turn_key
            } else {
                let mut suffix = index;
                loop {
                    let disambiguated = format!("{base_turn_key}#{suffix}");
                    if seen_turn_keys.insert(disambiguated.clone()) {
                        break disambiguated;
                    }
                    suffix += 1;
                }
            };

            for (model_index, (model_id, usage, split_cost)) in
                agent_host_model_rows(turn, session_model.as_deref(), root_untrustworthy_cost)
                    .into_iter()
                    .enumerate()
            {
                let turn_segment = match (started_only, split_cost) {
                    (false, false) => "turn",
                    (false, true) => "turn-split",
                    (true, false) => "turn-started",
                    (true, true) => "turn-started-split",
                };
                let key = format!(
                    "{AGENT_HOST_USAGE_DEDUP_PREFIX}{}:{turn_segment}:{turn_key}:{model_id}",
                    metadata.session_id
                );
                let ticks = usage.cost_usd_ticks;
                emitted.push((
                    agent_host_message(
                        &metadata,
                        model_id,
                        timestamp,
                        usage,
                        key,
                        model_index == 0,
                    ),
                    ticks,
                ));
            }
        }
    }

    if let Some(session) = session_obj {
        if emitted.is_empty() {
            let bounded = explicit_updated_at.is_some();
            for (model_index, (model_id, usage, split_cost)) in agent_host_model_rows(
                session,
                metadata.model_id.as_deref(),
                root_untrustworthy_cost,
            )
            .into_iter()
            .enumerate()
            {
                let session_segment = match (bounded, split_cost) {
                    (true, false) => "session",
                    (true, true) => "session-split",
                    (false, false) => "session-unbounded",
                    (false, true) => "session-unbounded-split",
                };
                let key = format!(
                    "{AGENT_HOST_USAGE_DEDUP_PREFIX}{}:{session_segment}:{model_id}",
                    metadata.session_id
                );
                let ticks = usage.cost_usd_ticks;
                emitted.push((
                    agent_host_message(
                        &metadata,
                        model_id,
                        metadata.timestamp,
                        usage,
                        key,
                        model_index == 0,
                    ),
                    ticks,
                ));
            }
        } else if let Some(session_usage) = GrokUsage::from_usage_object(session, None) {
            append_agent_host_session_gap(
                &metadata,
                explicit_updated_at,
                session,
                &session_usage,
                &mut emitted,
            );
            reconcile_agent_host_session_bill(
                &metadata.session_id,
                &value,
                session,
                &session_usage,
                any_turn_untrustworthy_cost,
                &mut emitted,
            );
        }
    }

    emitted
        .into_iter()
        .map(|(mut msg, _)| {
            msg.grok_snapshot_updated_at = explicit_updated_at;
            msg
        })
        .collect()
}

fn append_agent_host_session_gap(
    metadata: &GrokMetadata,
    explicit_updated_at: Option<i64>,
    session: &Value,
    session_usage: &GrokUsage,
    emitted: &mut Vec<(UnifiedMessage, Option<i64>)>,
) {
    let mut covered = TokenBreakdown::default();
    let mut covered_calls = 0i64;
    for (msg, _) in emitted.iter() {
        add_token_breakdown(&mut covered, &msg.tokens);
        covered_calls = covered_calls.saturating_add(i64::from(msg.message_count.max(0)));
    }
    let gap_total = session_usage.tokens.total().saturating_sub(covered.total());
    if gap_total <= 0 {
        return;
    }

    let s = &session_usage.tokens;
    let gap_tokens = if s.input >= covered.input
        && s.output >= covered.output
        && s.cache_read >= covered.cache_read
        && s.cache_write >= covered.cache_write
        && s.reasoning >= covered.reasoning
    {
        TokenBreakdown {
            input: s.input - covered.input,
            output: s.output - covered.output,
            cache_read: s.cache_read - covered.cache_read,
            cache_write: s.cache_write - covered.cache_write,
            cache_write_1h: 0,
            reasoning: s.reasoning - covered.reasoning,
        }
    } else {
        TokenBreakdown {
            input: gap_total,
            ..Default::default()
        }
    };
    let latest_turn_ts = emitted.iter().map(|(msg, _)| msg.timestamp).max();
    // Anchor the session remainder to the snapshot's explicit `updatedAt` when
    // present (so trailing turns written after the last recorded turn keep their
    // completion clock for unified-log deduplication), falling back to the
    // latest turn timestamp when only file mtime is available.
    let timestamp = explicit_updated_at
        .or(latest_turn_ts)
        .unwrap_or(metadata.timestamp);
    let model_id = agent_host_fallback_model(session, metadata.model_id.as_deref())
        .unwrap_or_else(|| UNKNOWN_MODEL.to_string());
    let gap_usage = GrokUsage {
        tokens: gap_tokens,
        model_calls: session_usage
            .model_calls
            .saturating_sub(covered_calls)
            .max(1),
        cost_usd_ticks: None,
    };
    let gap_segment = if explicit_updated_at.is_some() {
        "session-gap"
    } else {
        "session-gap-unbounded"
    };
    emitted.push((
        agent_host_message(
            metadata,
            model_id,
            timestamp,
            gap_usage,
            format!(
                "{AGENT_HOST_USAGE_DEDUP_PREFIX}{}:{gap_segment}",
                metadata.session_id
            ),
            true,
        ),
        None,
    ));
}

/// Preserves a complete, trustworthy session-level bill across emitted turn
/// (and optional session-gap) rows when their summed tokens and call count
/// reconcile with `session` exactly. Partial or incomplete bills, and sessions
/// whose turns do not reconcile bucket-for-bucket, are left untouched.
fn reconcile_agent_host_session_bill(
    session_id: &str,
    root: &Value,
    session: &Value,
    session_usage: &GrokUsage,
    any_turn_untrustworthy_cost: bool,
    emitted: &mut [(UnifiedMessage, Option<i64>)],
) {
    if emitted.is_empty()
        || any_turn_untrustworthy_cost
        || usage_has_untrustworthy_cost(root)
        || usage_has_untrustworthy_cost(session)
        || model_usage_has_untrustworthy_cost(session)
    {
        return;
    }
    let Some(session_ticks) = session_usage.cost_usd_ticks else {
        return;
    };

    let mut total_tokens = TokenBreakdown::default();
    let mut total_calls = 0i64;
    for (msg, _) in emitted.iter() {
        add_token_breakdown(&mut total_tokens, &msg.tokens);
        total_calls = total_calls.saturating_add(i64::from(msg.message_count.max(0)));
    }
    if total_tokens != session_usage.tokens {
        return;
    }
    if extract_explicit_model_calls(session).is_some_and(|expected| total_calls != expected) {
        return;
    }

    // When `session.modelUsage` carries a complete per-model breakdown whose
    // per-model tokens and call counts match `emitted` exactly (no session-gap),
    // reconcile each model against its session per-model bill so trustworthy
    // per-model prices (including $0.00) survive onto unpriced multi-model turns.
    if session.get("modelUsage").is_some()
        && !emitted
            .iter()
            .any(|(msg, _)| is_agent_host_session_gap(msg))
    {
        let session_rows = agent_host_model_rows(session, None, false);
        if session_rows.len() >= 2
            && session_rows
                .iter()
                .all(|(_, usage, _)| usage.cost_usd_ticks.is_some())
        {
            let mut by_model: HashMap<crate::sessions::SharedStr, Vec<usize>> = HashMap::new();
            for (idx, (msg, _)) in emitted.iter().enumerate() {
                by_model.entry(msg.model_id.clone()).or_default().push(idx);
            }
            let per_model_reconcilable = by_model.len() == session_rows.len()
                && session_rows.iter().all(|(model_id, s_usage, _)| {
                    let Some(indices) = by_model.get(model_id.as_str()) else {
                        return false;
                    };
                    let mut m_tokens = TokenBreakdown::default();
                    let mut m_calls = 0i64;
                    for &idx in indices {
                        add_token_breakdown(&mut m_tokens, &emitted[idx].0.tokens);
                        m_calls =
                            m_calls.saturating_add(i64::from(emitted[idx].0.message_count.max(0)));
                    }
                    m_tokens == s_usage.tokens && m_calls == s_usage.model_calls
                });
            if per_model_reconcilable {
                for (model_id, s_usage, session_split) in session_rows {
                    let Some(model_ticks) = s_usage.cost_usd_ticks else {
                        continue;
                    };
                    let indices = &by_model[model_id.as_str()];
                    let mut entries: Vec<(i64, Option<i64>)> = indices
                        .iter()
                        .map(|&idx| (emitted[idx].0.tokens.total(), emitted[idx].1))
                        .collect();
                    let trustworthy = reconcile_cost_ticks(&mut entries, model_ticks);
                    for ((&idx, (_, new_ticks)), is_trustworthy) in
                        indices.iter().zip(entries).zip(trustworthy)
                    {
                        let (msg, stored_ticks) = &mut emitted[idx];
                        if let Some(ticks) = new_ticks {
                            *stored_ticks = Some(ticks);
                            msg.cost = (ticks as f64) * 1e-10;
                            msg.mark_provider_reported_cost();
                        }
                        if session_split || !is_trustworthy {
                            mark_agent_host_split_cost_key(&mut msg.dedup_key, session_id);
                        }
                    }
                }
                return;
            }
        }
    }

    let mut entries: Vec<(i64, Option<i64>)> = emitted
        .iter()
        .map(|(msg, ticks)| (msg.tokens.total(), *ticks))
        .collect();
    let trustworthy = reconcile_cost_ticks(&mut entries, session_ticks);
    for (((msg, stored_ticks), (_, new_ticks)), is_trustworthy) in
        emitted.iter_mut().zip(entries).zip(trustworthy)
    {
        if let Some(ticks) = new_ticks {
            *stored_ticks = Some(ticks);
            msg.cost = (ticks as f64) * 1e-10;
            msg.mark_provider_reported_cost();
        }
        if !is_trustworthy {
            mark_agent_host_split_cost_key(&mut msg.dedup_key, session_id);
        }
    }
}

fn mark_agent_host_split_cost_key(dedup_key: &mut Option<String>, session_id: &str) {
    let Some(key) = dedup_key.as_mut() else {
        return;
    };
    let prefix = format!("{AGENT_HOST_USAGE_DEDUP_PREFIX}{session_id}");
    let Some(rest) = key.strip_prefix(&prefix) else {
        return;
    };
    let replacement = [
        (":turn:", ":turn-split:"),
        (":turn-started:", ":turn-started-split:"),
        (":session:", ":session-split:"),
        (":session-unbounded:", ":session-unbounded-split:"),
    ]
    .into_iter()
    .find_map(|(from, to)| {
        rest.strip_prefix(from)
            .map(|after| format!("{prefix}{to}{after}"))
    });
    if let Some(updated) = replacement {
        *key = updated;
    }
}

fn agent_host_message(
    metadata: &GrokMetadata,
    model_id: String,
    timestamp: i64,
    usage: GrokUsage,
    dedup_key: String,
    is_turn_start: bool,
) -> UnifiedMessage {
    let mut message = message_from_tokens(
        metadata,
        model_id,
        timestamp,
        usage.tokens,
        dedup_key,
        is_turn_start,
    );
    if usage.model_calls > 0 {
        message.message_count = usage.model_calls.clamp(1, i64::from(i32::MAX)) as i32;
    }
    if let Some(ticks) = usage.cost_usd_ticks {
        message.cost = (ticks as f64) * 1e-10;
        message.mark_provider_reported_cost();
    }
    message
}

fn first_non_empty_str(value: &Value, keys: &[&str]) -> Option<String> {
    keys.iter().find_map(|key| {
        extract_string(value.get(*key))
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    })
}

fn first_timestamp_ms(value: &Value, keys: &[&str]) -> Option<i64> {
    keys.iter()
        .find_map(|key| value.get(*key).and_then(parse_timestamp_value))
}

fn first_non_negative_i64(value: &Value, keys: &[&str]) -> Option<i64> {
    keys.iter()
        .find_map(|key| extract_i64(value.get(*key)).filter(|n| *n >= 0))
}

fn agent_host_fallback_model(container: &Value, default_model: Option<&str>) -> Option<String> {
    first_non_empty_str(
        container,
        &["primaryModelId", "primary_model_id", "modelId", "model_id"],
    )
    .or_else(|| {
        let models = container.get("modelUsage")?.as_object()?;
        (models.len() == 1)
            .then(|| models.keys().next())
            .flatten()
            .map(|k| k.trim())
            .filter(|k| !k.is_empty())
            .map(ToOwned::to_owned)
    })
    .or_else(|| {
        default_model
            .map(str::trim)
            .filter(|m| !m.is_empty())
            .map(ToOwned::to_owned)
    })
}

/// Reconciles per-row `cost_usd_ticks` against an authoritative `total_ticks`.
///
/// Grok leaves zero costs out of `modelUsage`, so when the listed rows already
/// account for the whole bill the others get exactly zero (and stay
/// authoritative, so pricing does not estimate on top of the bill). If the
/// listed row costs disagree with `total_ticks` (either exceeding it or, when
/// every row is priced, failing to sum to it), they are not trusted and the
/// bill is split across every row instead.
///
/// Returns one bool per entry indicating whether that entry's resulting cost is
/// an independently trustworthy per-row price (`true`) rather than a
/// token-weighted split of a shared bill across multiple rows (`false`).
fn reconcile_cost_ticks(entries: &mut [(i64, Option<i64>)], total_ticks: i64) -> Vec<bool> {
    if total_ticks < 0 || entries.is_empty() {
        return vec![true; entries.len()];
    }
    let mut known_ticks = 0i128;
    let mut missing_indices = Vec::new();
    let mut trustworthy = vec![false; entries.len()];
    for (idx, (_, cost)) in entries.iter().enumerate() {
        if let Some(ticks) = cost {
            known_ticks += i128::from(*ticks);
            trustworthy[idx] = true;
        } else {
            missing_indices.push(idx);
        }
    }
    let total_ticks_i128 = i128::from(total_ticks);
    if missing_indices.is_empty() && known_ticks == total_ticks_i128 {
        return trustworthy;
    }
    let remaining_i128 = total_ticks_i128 - known_ticks;
    let (mut remaining_ticks, distributed_is_trustworthy) =
        if missing_indices.is_empty() || remaining_i128 < 0 {
            for (_, cost) in entries.iter_mut() {
                *cost = None;
            }
            trustworthy.fill(false);
            missing_indices = (0..entries.len()).collect();
            (total_ticks, entries.len() == 1)
        } else {
            let remaining = i64::try_from(remaining_i128).unwrap_or(total_ticks);
            (remaining, missing_indices.len() == 1 || remaining == 0)
        };

    let mut remaining_weight: i128 = missing_indices
        .iter()
        .map(|&idx| i128::from(entries[idx].0.max(0)))
        .sum();
    let count = missing_indices.len();
    for (pos, &idx) in missing_indices.iter().enumerate() {
        let weight = i128::from(entries[idx].0.max(0));
        let share = if pos + 1 == count {
            remaining_ticks
        } else if remaining_weight > 0 {
            let rounded = ((i128::from(remaining_ticks) * weight + (remaining_weight / 2))
                / remaining_weight) as i64;
            rounded.clamp(0, remaining_ticks)
        } else {
            remaining_ticks / (count - pos) as i64
        };
        // Mark every covered row authoritative (including $0.00 tiny-weight
        // shares) so pricing does not re-estimate on top of the full bill and
        // multi-model unified transfer still sees a complete authoritative turn.
        entries[idx].1 = Some(share);
        trustworthy[idx] = distributed_is_trustworthy;
        remaining_ticks = remaining_ticks.saturating_sub(share);
        remaining_weight = remaining_weight.saturating_sub(weight);
    }
    trustworthy
}

fn distribute_cost_ticks(rows: &mut [(String, GrokUsage, bool)], total_ticks: i64) {
    let mut entries: Vec<(i64, Option<i64>)> = rows
        .iter()
        .map(|(_, usage, _)| (usage.tokens.total(), usage.cost_usd_ticks))
        .collect();
    let trustworthy = reconcile_cost_ticks(&mut entries, total_ticks);
    for (((_, usage, split_cost), (_, new_ticks)), is_trustworthy) in
        rows.iter_mut().zip(entries).zip(trustworthy)
    {
        usage.cost_usd_ticks = new_ticks;
        *split_cost = !is_trustworthy;
    }
}

fn agent_host_model_rows(
    container: &Value,
    default_model: Option<&str>,
    root_untrustworthy_cost: bool,
) -> Vec<(String, GrokUsage, bool)> {
    let aggregate = GrokUsage::from_usage_object(container, None);
    let untrustworthy_cost = root_untrustworthy_cost
        || usage_has_untrustworthy_cost(container)
        || model_usage_has_untrustworthy_cost(container);
    let direct_calls = extract_direct_model_calls(container);

    if let Some(model_usage) = container.get("modelUsage").and_then(Value::as_object) {
        let mut keys: Vec<&String> = model_usage.keys().collect();
        keys.sort_unstable();
        let mut rows = Vec::new();
        let mut accounted_tokens = TokenBreakdown::default();
        let mut accounted_calls = 0i64;
        let mut all_entries_have_explicit_calls = true;
        for key in keys {
            let Some(entry) = model_usage.get(key) else {
                continue;
            };
            let Some(mut usage) = GrokUsage::from_usage_object(entry, None) else {
                continue;
            };
            if extract_direct_model_calls(entry).is_none() {
                all_entries_have_explicit_calls = false;
            }
            if untrustworthy_cost {
                usage.cost_usd_ticks = None;
            }
            add_token_breakdown(&mut accounted_tokens, &usage.tokens);
            accounted_calls = accounted_calls.saturating_add(usage.model_calls);
            let model_id = match key.trim() {
                "" => UNKNOWN_MODEL.to_string(),
                trimmed => trimmed.to_string(),
            };
            rows.push((model_id, usage, false));
        }

        if rows.len() == 1 && !all_entries_have_explicit_calls {
            if let Some(calls) = direct_calls {
                rows[0].1.model_calls = calls;
                accounted_calls = calls;
                all_entries_have_explicit_calls = true;
            }
        }

        let tokens_match = aggregate
            .as_ref()
            .is_none_or(|agg| accounted_tokens == agg.tokens);
        let calls_match = match direct_calls {
            Some(expected) => all_entries_have_explicit_calls && accounted_calls == expected,
            None => true,
        };

        if !rows.is_empty() && tokens_match && calls_match {
            if !untrustworthy_cost {
                if let Some(total_ticks) = aggregate.as_ref().and_then(|agg| agg.cost_usd_ticks) {
                    distribute_cost_ticks(&mut rows, total_ticks);
                }
            }
            return rows;
        }
    }

    aggregate
        .map(|mut usage| {
            if untrustworthy_cost {
                usage.cost_usd_ticks = None;
            }
            let model_id = agent_host_fallback_model(container, default_model)
                .unwrap_or_else(|| UNKNOWN_MODEL.to_string());
            vec![(model_id, usage, false)]
        })
        .unwrap_or_default()
}

fn read_agent_host_metadata(
    usage_path: &Path,
    usage: &Value,
    session_obj: Option<&Value>,
) -> (GrokMetadata, Option<i64>) {
    let session_dir = usage_path.parent();
    let mut metadata = GrokMetadata {
        session_id: first_non_empty_str(usage, &["sessionId", "session_id"])
            .or_else(|| {
                session_dir
                    .and_then(|d| d.file_name())
                    .and_then(|n| n.to_str())
                    .map(str::trim)
                    .filter(|id| !id.is_empty())
                    .map(ToOwned::to_owned)
            })
            .unwrap_or_else(|| "unknown".to_string()),
        model_id: None,
        timestamp: file_modified_timestamp_ms(usage_path),
        workspace_key: None,
        workspace_label: None,
    };

    let meta_updated_at =
        session_dir.and_then(|dir| read_agent_host_dir_metadata(dir, &mut metadata));
    let explicit_updated_at = first_timestamp_ms(usage, &["updatedAt", "updated_at"])
        .or_else(|| session_obj.and_then(|s| first_timestamp_ms(s, &["updatedAt", "updated_at"])))
        .or(meta_updated_at);
    if let Some(ts) = explicit_updated_at {
        metadata.timestamp = ts;
    }

    (metadata, explicit_updated_at)
}

fn read_agent_host_dir_metadata(session_dir: &Path, metadata: &mut GrokMetadata) -> Option<i64> {
    let mut meta_updated_at = None;
    if let Some(value) = read_file_or_none(&session_dir.join("meta.json"))
        .and_then(|data| serde_json::from_slice::<Value>(&data).ok())
    {
        if metadata.session_id == "unknown" {
            if let Some(id) = first_non_empty_str(&value, &["sessionId", "session_id"]) {
                metadata.session_id = id;
            }
        }
        if metadata.workspace_key.is_none() {
            let workspace_raw = value
                .get("workspacePaths")
                .and_then(Value::as_array)
                .and_then(|paths| {
                    paths.iter().find_map(|entry| {
                        extract_string(Some(entry))
                            .filter(|s| !s.trim().is_empty())
                            .map(|s| s.trim().to_string())
                    })
                })
                .or_else(|| first_non_empty_str(&value, &["workspacePath", "workspace"]));
            if let Some(key) = workspace_raw.and_then(|raw| normalize_workspace_key(&raw)) {
                metadata.workspace_label = workspace_label_from_key(&key);
                metadata.workspace_key = Some(key);
            }
        }
        meta_updated_at = first_timestamp_ms(&value, &["updatedAtMs", "updatedAt"]);
        if let Some(ts) =
            meta_updated_at.or_else(|| first_timestamp_ms(&value, &["createdAtMs", "createdAt"]))
        {
            metadata.timestamp = ts;
        }
    }

    if metadata.model_id.is_none() {
        if let Some(data) = read_file_or_none(&session_dir.join("grok-session-model")) {
            let trimmed = String::from_utf8_lossy(&data).trim().to_string();
            if !trimmed.is_empty() {
                metadata.model_id = Some(trimmed);
            }
        }
    }
    meta_updated_at
}

/// Dispatch between Grok's legacy per-session updates, agent-host usage
/// snapshots, and unified log without accepting unrelated files under the
/// Grok home directory.
pub fn parse_grok_file(path: &Path) -> Vec<UnifiedMessage> {
    match path.file_name().and_then(|name| name.to_str()) {
        Some("updates.jsonl") => parse_grok_updates_file(path),
        Some("unified.jsonl") => parse_grok_unified_log_file(path),
        Some("usage.json") => parse_grok_agent_host_usage_file(path),
        _ => Vec::new(),
    }
}

/// Return the files and directories that can affect metadata attached to a
/// Grok parse result. The unified parser reads every session under the Grok
/// home (both legacy `sessions/` and `agent-host/sessions/`), so the root,
/// session directories, and metadata siblings all participate in its source
/// fingerprint. Agent-host `usage.json` files also track sibling
/// `updates.jsonl` (whose presence marks a legacy session directory whose
/// companion `usage.json` is skipped), while legacy `updates.jsonl` files only
/// need their own sibling metadata.
pub(crate) fn grok_related_paths(path: &Path) -> Vec<(String, PathBuf)> {
    match path.file_name().and_then(|name| name.to_str()) {
        Some("usage.json") => {
            let parent = path.parent().unwrap_or_else(|| Path::new("."));
            return ["meta.json", "grok-session-model", "updates.jsonl"]
                .into_iter()
                .map(|name| (name.to_string(), parent.join(name)))
                .collect();
        }
        Some("unified.jsonl") => {}
        _ => {
            let parent = path.parent().unwrap_or_else(|| Path::new("."));
            return ["signals.json", "summary.json", "events.jsonl"]
                .into_iter()
                .map(|name| (name.to_string(), parent.join(name)))
                .collect();
        }
    }

    let Some(grok_home) = path.parent().and_then(Path::parent) else {
        return Vec::new();
    };
    let sessions_root = grok_home.join("sessions");
    let mut related = vec![("sessions-directory".to_string(), sessions_root.clone())];

    if let Some((_, workspaces)) = unified_session_tree(path) {
        for (workspace_dir, session_dirs) in workspaces {
            let workspace_suffix = cache_path_suffix(grok_home, &workspace_dir);
            related.push((
                format!("sessions-workspace:{workspace_suffix}"),
                workspace_dir.clone(),
            ));
            for session_dir in session_dirs {
                let session_suffix = cache_path_suffix(grok_home, &session_dir);
                related.push((
                    format!("sessions-session:{session_suffix}"),
                    session_dir.clone(),
                ));
                for file_name in [
                    "updates.jsonl",
                    "summary.json",
                    "events.jsonl",
                    "signals.json",
                ] {
                    related.push((
                        format!("sessions-file:{session_suffix}/{file_name}"),
                        session_dir.join(file_name),
                    ));
                }
            }
        }
    }

    let agent_host_root = grok_home.join("agent-host").join("sessions");
    related.push((
        "agent-host-sessions-directory".to_string(),
        agent_host_root.clone(),
    ));
    for session_dir in agent_host_session_dirs(grok_home) {
        let session_suffix = cache_path_suffix(grok_home, &session_dir);
        for file_name in ["meta.json", "grok-session-model"] {
            related.push((
                format!("agent-host-file:{session_suffix}/{file_name}"),
                session_dir.join(file_name),
            ));
        }
    }

    related
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct GrokAggregateCoverageKey {
    session_id: String,
    input: i64,
    output: i64,
    cache_read: i64,
    cache_write: i64,
    cache_write_1h: i64,
    reasoning: i64,
    calls: usize,
}

fn aggregate_coverage_key(
    session_id: &str,
    tokens: &TokenBreakdown,
    calls: usize,
) -> GrokAggregateCoverageKey {
    GrokAggregateCoverageKey {
        session_id: session_id.to_string(),
        input: tokens.input,
        output: tokens.output,
        cache_read: tokens.cache_read,
        cache_write: tokens.cache_write,
        cache_write_1h: tokens.cache_write_1h,
        reasoning: tokens.reasoning,
        calls,
    }
}

fn add_token_breakdown(total: &mut TokenBreakdown, usage: &TokenBreakdown) {
    total.input = total.input.saturating_add(usage.input);
    total.output = total.output.saturating_add(usage.output);
    total.cache_read = total.cache_read.saturating_add(usage.cache_read);
    total.cache_write = total.cache_write.saturating_add(usage.cache_write);
    total.cache_write_1h = total.cache_write_1h.saturating_add(usage.cache_write_1h);
    total.reasoning = total.reasoning.saturating_add(usage.reasoning);
}

struct UnifiedTurnCoverage {
    by_aggregate: HashMap<GrokAggregateCoverageKey, Vec<Vec<usize>>>,
    by_session: HashMap<String, Vec<(TokenBreakdown, Vec<usize>)>>,
}

/// Complete unified turns keyed by their summed token breakdown and call
/// count (and grouped per session for session-level rollups). Each entry holds
/// the indices of the unified rows of one such turn, so a lower-priority
/// record that matches it can hand its reported cost to them.
fn unified_turn_coverage(messages: &[UnifiedMessage]) -> UnifiedTurnCoverage {
    let mut by_session_rows: HashMap<&str, Vec<(usize, &UnifiedMessage)>> = HashMap::new();
    for (index, message) in messages
        .iter()
        .enumerate()
        .filter(|(_, message)| is_unified_log_message(message))
    {
        by_session_rows
            .entry(&message.session_id)
            .or_default()
            .push((index, message));
    }

    let mut by_aggregate: HashMap<GrokAggregateCoverageKey, Vec<Vec<usize>>> = HashMap::new();
    let mut by_session: HashMap<String, Vec<(TokenBreakdown, Vec<usize>)>> = HashMap::new();
    for (session_id, mut session_messages) in by_session_rows {
        session_messages.sort_by_key(|(_, message)| message.timestamp);
        let mut turn: Option<(TokenBreakdown, Vec<usize>)> = None;

        for (index, message) in session_messages {
            if message.is_turn_start {
                if let Some((tokens, rows)) = turn.take() {
                    by_aggregate
                        .entry(aggregate_coverage_key(session_id, &tokens, rows.len()))
                        .or_default()
                        .push(rows.clone());
                    by_session
                        .entry(session_id.to_string())
                        .or_default()
                        .push((tokens, rows));
                }
                turn = Some((TokenBreakdown::default(), Vec::new()));
            }
            let Some((tokens, rows)) = turn.as_mut() else {
                // A clipped unified log can begin in the middle of a turn. It
                // cannot prove coverage of a complete legacy aggregate.
                continue;
            };
            add_token_breakdown(tokens, &message.tokens);
            rows.push(index);
        }

        if let Some((tokens, rows)) = turn {
            by_aggregate
                .entry(aggregate_coverage_key(session_id, &tokens, rows.len()))
                .or_default()
                .push(rows.clone());
            by_session
                .entry(session_id.to_string())
                .or_default()
                .push((tokens, rows));
        }
    }
    UnifiedTurnCoverage {
        by_aggregate,
        by_session,
    }
}

/// Claims an unconsumed unified turn from `candidates`. With `written_at`, a
/// turn qualifies only if it started at or before that time (a usage record or
/// agent-host turn is written when its turn completes), and the latest such
/// turn wins, so identical token signatures in one session resolve to the
/// nearest preceding turn.
fn claim_unified_turn(
    candidates: Option<&Vec<Vec<usize>>>,
    messages: &[UnifiedMessage],
    consumed: &mut [bool],
    written_at: Option<i64>,
) -> Option<Vec<usize>> {
    let available = candidates?
        .iter()
        .filter(|rows| !rows.is_empty() && rows.iter().all(|&row| !consumed[row]));
    let rows = match written_at {
        Some(written_at) => available
            .filter(|rows| {
                rows.iter()
                    .all(|&row| messages[row].timestamp <= written_at)
            })
            .max_by_key(|rows| messages[rows[0]].timestamp)?,
        None => available.into_iter().next()?,
    };
    for &row in rows {
        consumed[row] = true;
    }
    Some(rows.clone())
}

/// Claims an unconsumed unified turn from `candidates` that started at or
/// after `started_at` (for `startedAt`-only turns lacking a completion clock),
/// choosing the earliest qualifying turn.
fn claim_unified_turn_at_or_after(
    candidates: Option<&Vec<Vec<usize>>>,
    messages: &[UnifiedMessage],
    consumed: &mut [bool],
    started_at: i64,
) -> Option<Vec<usize>> {
    let rows = candidates?
        .iter()
        .filter(|rows| !rows.is_empty() && rows.iter().all(|&row| !consumed[row]))
        .filter(|rows| messages[rows[0]].timestamp >= started_at)
        .min_by_key(|rows| messages[rows[0]].timestamp)?;
    for &row in rows {
        consumed[row] = true;
    }
    Some(rows.clone())
}

/// Claims all remaining unconsumed unified turns in `session_id` (starting at
/// or before `max_start_ts`, when bounded by a snapshot's explicit `updatedAt`)
/// when their summed token breakdown and call count match a session-level
/// agent-host rollup (`:session:` or `:session-gap`) exactly.
fn claim_unified_session_turns(
    by_session: &HashMap<String, Vec<(TokenBreakdown, Vec<usize>)>>,
    messages: &[UnifiedMessage],
    session_id: &str,
    consumed: &mut [bool],
    expected_tokens: &TokenBreakdown,
    expected_calls: usize,
    max_start_ts: Option<i64>,
) -> Option<Vec<usize>> {
    let turns = by_session.get(session_id)?;
    let mut sum_tokens = TokenBreakdown::default();
    let mut matched_rows = Vec::new();
    for (tokens, rows) in turns {
        if rows.is_empty() || rows.iter().any(|&row| consumed[row]) {
            continue;
        }
        if max_start_ts
            .is_some_and(|max_ts| rows.iter().any(|&row| messages[row].timestamp > max_ts))
        {
            continue;
        }
        add_token_breakdown(&mut sum_tokens, tokens);
        matched_rows.extend_from_slice(rows);
    }
    if matched_rows.is_empty()
        || sum_tokens != *expected_tokens
        || matched_rows.len() != expected_calls
    {
        return None;
    }
    for &row in &matched_rows {
        consumed[row] = true;
    }
    Some(matched_rows)
}

fn token_breakdown_fits(part: &TokenBreakdown, whole: &TokenBreakdown) -> bool {
    part.input <= whole.input
        && part.output <= whole.output
        && part.cache_read <= whole.cache_read
        && part.cache_write <= whole.cache_write
        && part.cache_write_1h <= whole.cache_write_1h
        && part.reasoning <= whole.reasoning
}

/// Claims unconsumed unified turns of `session_id`, oldest first, that started
/// at or before `max_start_ts` (when bounded by a snapshot's explicit
/// `updatedAt`) while their running token breakdown and call count still fit
/// inside a session-level agent-host rollup bucket by bucket. Used once exact
/// matches fail: a partial unified log covers only part of the rollup, and a
/// log that runs ahead of the `usage.json` snapshot holds turns the rollup does
/// not include.
fn claim_unified_session_turns_within(
    by_session: &HashMap<String, Vec<(TokenBreakdown, Vec<usize>)>>,
    messages: &[UnifiedMessage],
    session_id: &str,
    consumed: &mut [bool],
    limit_tokens: &TokenBreakdown,
    limit_calls: usize,
    max_start_ts: Option<i64>,
) -> Vec<usize> {
    let Some(turns) = by_session.get(session_id) else {
        return Vec::new();
    };
    let mut sum_tokens = TokenBreakdown::default();
    let mut sum_calls = 0usize;
    let mut claimed = Vec::new();
    for (tokens, rows) in turns {
        if rows.is_empty() || rows.iter().any(|&row| consumed[row]) {
            continue;
        }
        if max_start_ts
            .is_some_and(|max_ts| rows.iter().any(|&row| messages[row].timestamp > max_ts))
        {
            continue;
        }
        let mut next_tokens = sum_tokens.clone();
        add_token_breakdown(&mut next_tokens, tokens);
        let next_calls = sum_calls.saturating_add(rows.len());
        if next_calls > limit_calls || !token_breakdown_fits(&next_tokens, limit_tokens) {
            continue;
        }
        sum_tokens = next_tokens;
        sum_calls = next_calls;
        claimed.extend_from_slice(rows);
    }
    for &row in &claimed {
        consumed[row] = true;
    }
    claimed
}

/// Claims kept legacy usage records of `session_id`, oldest first, that were
/// recorded at or before `max_ts` (when bounded by a snapshot's explicit
/// `updatedAt`) while they still fit inside a session-level agent-host rollup
/// bucket by bucket.
fn claim_legacy_rows_within(
    messages: &[UnifiedMessage],
    keep: &[bool],
    session_id: &str,
    limit_tokens: &TokenBreakdown,
    limit_calls: usize,
    max_ts: Option<i64>,
) -> Vec<usize> {
    let mut candidates: Vec<usize> = messages
        .iter()
        .enumerate()
        .filter(|(idx, msg)| {
            keep[*idx]
                && msg.session_id.as_str() == session_id
                && is_legacy_usage_message(msg)
                && max_ts.is_none_or(|max| msg.timestamp <= max)
        })
        .map(|(idx, _)| idx)
        .collect();
    candidates.sort_by(|&a, &b| {
        (messages[a].timestamp, messages[a].dedup_key.as_deref())
            .cmp(&(messages[b].timestamp, messages[b].dedup_key.as_deref()))
    });
    let mut sum_tokens = TokenBreakdown::default();
    let mut sum_calls = 0usize;
    let mut claimed = Vec::new();
    for idx in candidates {
        let mut next_tokens = sum_tokens.clone();
        add_token_breakdown(&mut next_tokens, &messages[idx].tokens);
        let next_calls = sum_calls.saturating_add(messages[idx].message_count.max(0) as usize);
        if next_calls > limit_calls || !token_breakdown_fits(&next_tokens, limit_tokens) {
            continue;
        }
        sum_tokens = next_tokens;
        sum_calls = next_calls;
        claimed.push(idx);
    }
    claimed
}

/// Removes the claimed rows' tokens and calls from a session-level agent-host
/// rollup so only the remainder that no other source covers stays counted.
/// Rollup rows of the claimed row's model absorb it first; rows left without
/// tokens are dropped. A provider-reported rollup cost shrinks with its
/// tokens, and each priced row's removed share is returned for transfer onto
/// the claimed rows.
fn shrink_agent_host_rollup(
    messages: &mut [UnifiedMessage],
    rollup_rows: &[usize],
    claimed_rows: &[usize],
    keep: &mut [bool],
) -> (Vec<(usize, f64)>, bool) {
    let original_totals: Vec<i64> = rollup_rows
        .iter()
        .map(|&row| messages[row].tokens.total())
        .collect();
    let mut borrowed_cross_model = false;
    for &claimed in claimed_rows {
        let mut need = messages[claimed].tokens.clone();
        let mut need_calls = messages[claimed].message_count.max(0);
        let claimed_model = messages[claimed].model_id.clone();
        let mut order = rollup_rows.to_vec();
        order.sort_by_key(|&row| messages[row].model_id != claimed_model);
        for row in order {
            let mut took_any = false;
            let tokens = &mut messages[row].tokens;
            for (have, want) in [
                (&mut tokens.input, &mut need.input),
                (&mut tokens.output, &mut need.output),
                (&mut tokens.cache_read, &mut need.cache_read),
                (&mut tokens.cache_write, &mut need.cache_write),
                (&mut tokens.cache_write_1h, &mut need.cache_write_1h),
                (&mut tokens.reasoning, &mut need.reasoning),
            ] {
                let take = (*have).min(*want).max(0);
                if take > 0 {
                    took_any = true;
                }
                *have -= take;
                *want -= take;
            }
            tokens.cache_write_1h = tokens.cache_write_1h.min(tokens.cache_write);
            let take_calls = messages[row].message_count.max(0).min(need_calls);
            messages[row].message_count -= take_calls;
            need_calls -= take_calls;
            if took_any && claimed_model != UNKNOWN_MODEL && messages[row].model_id != claimed_model
            {
                borrowed_cross_model = true;
            }
        }
    }

    let mut moved_costs = Vec::new();
    for (&row, original_total) in rollup_rows.iter().zip(original_totals) {
        let remaining_total = messages[row].tokens.total();
        let priced = messages[row].has_authoritative_cost();
        let original_cost = messages[row].cost;
        if remaining_total <= 0 {
            keep[row] = false;
            if priced {
                moved_costs.push((row, original_cost));
            }
            continue;
        }
        // Tokens remain, so at least one request produced them.
        messages[row].message_count = messages[row].message_count.max(1);
        if priced && original_total > 0 && remaining_total < original_total {
            let kept_cost = original_cost * (remaining_total as f64 / original_total as f64);
            messages[row].cost = kept_cost;
            moved_costs.push((row, original_cost - kept_cost));
        }
    }
    (moved_costs, borrowed_cross_model)
}

/// Returns `true` when `sources` is a multi-model group whose distinct known
/// models match the set of models identified by `targets` one-for-one, so
/// trustworthy per-model prices (including `$0.00`) can land directly on their
/// matching covering rows without stranding any model's bill.
fn can_place_per_model(
    messages: &[UnifiedMessage],
    sources: &[(usize, f64)],
    targets: &[usize],
) -> bool {
    if sources.len() < 2 || targets.is_empty() {
        return false;
    }
    let mut source_models: HashSet<&str> = HashSet::with_capacity(sources.len());
    for &(row, _) in sources {
        let model = messages[row].model_id.as_str();
        if model == UNKNOWN_MODEL || !source_models.insert(model) {
            return false;
        }
    }
    let mut target_models: HashSet<&str> = HashSet::with_capacity(source_models.len());
    for &row in targets {
        let model = messages[row].model_id.as_str();
        if !source_models.contains(model) {
            return false;
        }
        target_models.insert(model);
    }
    target_models.len() == source_models.len()
}

/// Reported cost to move from covered agent-host rows onto the rows that
/// replace them. A fully priced multi-model unit preserves trustworthy
/// per-model prices (including `$0.00`) onto covering rows that identify the
/// same models, and also carries the unit total so any remaining unpriced or
/// unknown-model rows still receive the full bill. A partly priced multi-model
/// unit moves each trustworthy priced model's cost separately onto covering
/// rows of the same model.
#[derive(Default)]
struct PendingCostTransfers {
    exact_per_model: Vec<(crate::sessions::SharedStr, Vec<usize>, f64)>,
    full: Vec<(Vec<usize>, f64)>,
    partial_per_model: Vec<(crate::sessions::SharedStr, Vec<usize>, f64)>,
}

impl PendingCostTransfers {
    fn queue(
        &mut self,
        messages: &[UnifiedMessage],
        sources: &[(usize, f64)],
        fully_priced: bool,
        allow_per_model: bool,
        targets: &[usize],
    ) {
        if targets.is_empty() || sources.is_empty() {
            return;
        }
        if fully_priced {
            if allow_per_model && can_place_per_model(messages, sources, targets) {
                for &(row, cost) in sources {
                    if !is_agent_host_split_cost_row(&messages[row]) {
                        self.exact_per_model.push((
                            messages[row].model_id.clone(),
                            targets.to_vec(),
                            cost,
                        ));
                    }
                }
            }
            self.full
                .push((targets.to_vec(), sources.iter().map(|(_, cost)| cost).sum()));
        } else if allow_per_model {
            for &(row, cost) in sources {
                if messages[row].model_id != UNKNOWN_MODEL
                    && !is_agent_host_split_cost_row(&messages[row])
                {
                    self.partial_per_model.push((
                        messages[row].model_id.clone(),
                        targets.to_vec(),
                        cost,
                    ));
                }
            }
        }
    }

    fn queue_unit(&mut self, messages: &[UnifiedMessage], unit_rows: &[usize], targets: &[usize]) {
        let sources: Vec<(usize, f64)> = unit_rows
            .iter()
            .filter(|&&row| messages[row].has_authoritative_cost())
            .map(|&row| (row, messages[row].cost))
            .collect();
        let fully_priced = !unit_rows.is_empty() && sources.len() == unit_rows.len();
        self.queue(messages, &sources, fully_priced, true, targets);
    }
}

/// Moves one priced model's share onto covering rows attributed to that model,
/// preserving any already-authoritative rows of that model and filling the
/// remaining share across still-unpriced ones. Without a matching row the share
/// cannot be placed, and the covering rows keep their estimates.
fn transfer_reported_model_cost(
    messages: &mut [UnifiedMessage],
    model_id: &str,
    rows: &[usize],
    reported: f64,
) {
    let targets: Vec<usize> = rows
        .iter()
        .copied()
        .filter(|&row| messages[row].model_id.as_str() == model_id)
        .collect();
    transfer_reported_cost_fill_missing(messages, &targets, reported);
}

/// Claims the first unconsumed unified row from `candidates`.
fn claim_unified_row(candidates: Option<&Vec<usize>>, consumed: &mut [bool]) -> Option<usize> {
    let row = *candidates?.iter().find(|&&row| !consumed[row])?;
    consumed[row] = true;
    Some(row)
}

/// Claims an unconsumed unified row from `candidates` whose token breakdown
/// matches an agent-host single-call unit, preferring a compatible model when
/// multiple identical rows share the same timestamp.
fn claim_compatible_unified_row(
    candidates: Option<&Vec<usize>>,
    messages: &[UnifiedMessage],
    consumed: &mut [bool],
    tokens: &TokenBreakdown,
    model_id: Option<&str>,
) -> Option<usize> {
    let candidates = candidates?;
    let compatible = candidates.iter().copied().find(|&row| {
        !consumed[row]
            && messages[row].tokens == *tokens
            && model_id.is_none_or(|model| models_compatible(model, &messages[row].model_id))
    });
    let row = compatible.or_else(|| {
        candidates
            .iter()
            .copied()
            .find(|&row| !consumed[row] && messages[row].tokens == *tokens)
    })?;
    consumed[row] = true;
    Some(row)
}

/// Moves a covered lower-priority row's provider-reported cost onto the rows
/// that replace it. The turn total stays exactly what Grok reported; it is
/// split by each row's list-price estimate when every row has one (so a
/// long-context call keeps its larger share), otherwise by token count.
fn transfer_reported_cost(messages: &mut [UnifiedMessage], rows: &[usize], reported: f64) {
    if rows.is_empty()
        || rows
            .iter()
            .any(|&row| messages[row].has_authoritative_cost())
    {
        return;
    }
    let estimates: Vec<f64> = rows
        .iter()
        .map(|&row| messages[row].cost.max(0.0))
        .collect();
    // A row without a usable estimate would get no share, so fall back to
    // token weights unless every row is priced.
    let weights: Vec<f64> = if estimates.iter().all(|estimate| *estimate > 0.0) {
        estimates
    } else {
        rows.iter()
            .map(|&row| messages[row].tokens.total().max(0) as f64)
            .collect()
    };
    let weight_total: f64 = weights.iter().sum();
    for (&row, weight) in rows.iter().zip(weights) {
        let share = if weight_total > 0.0 {
            weight / weight_total
        } else {
            1.0 / rows.len() as f64
        };
        messages[row].cost = reported * share;
        messages[row].mark_provider_reported_cost();
    }
}

/// Transfers a complete turn's provider-reported cost onto covering rows,
/// preserving any already-authoritative per-model rows and filling the
/// remaining bill across unpriced rows so partial per-model costs do not drop
/// the rest of the turn's reported cost.
fn transfer_reported_cost_fill_missing(
    messages: &mut [UnifiedMessage],
    rows: &[usize],
    reported: f64,
) {
    if rows.is_empty() {
        return;
    }
    let mut known_cost = 0.0;
    let mut unpriced_rows = Vec::new();
    for &row in rows {
        if messages[row].has_authoritative_cost() {
            known_cost += messages[row].cost.max(0.0);
        } else {
            unpriced_rows.push(row);
        }
    }
    if unpriced_rows.is_empty() {
        return;
    }
    if unpriced_rows.len() == rows.len() {
        transfer_reported_cost(messages, rows, reported);
    } else {
        let remaining = reported - known_cost;
        if remaining >= -1e-12 {
            transfer_reported_cost(messages, &unpriced_rows, remaining.max(0.0));
        }
    }
}

/// Flattens per-file Grok parse results, keeping only the newest `usage.json`
/// snapshot of each agent-host session when several copies of one session's
/// file were scanned (for example a backup under `extraScanPaths.grok`).
///
/// `usage.json` is rewritten as a whole cumulative snapshot, so an older copy
/// is not a prefix of the live file: a turn still in progress there has a
/// `turn-started` key, and a remainder later attributed to turns has a
/// `session-gap` key. Row-level dedup cannot pair those with the live rows,
/// so the older copy is dropped as a whole. Usage only grows, so the copy with
/// the larger token total is newer; ties use explicit snapshot observation
/// time, then prefer per-turn rows, then the later row clock. Legacy and unified
/// files are append-only, so their copies are left to row-level dedup.
pub fn select_latest_agent_host_snapshots(files: Vec<Vec<UnifiedMessage>>) -> Vec<UnifiedMessage> {
    type SnapshotRank = (i64, Option<i64>, bool, i64, i64);
    let snapshot = |messages: &[UnifiedMessage]| -> Option<(String, SnapshotRank)> {
        let first = messages.first()?;
        let single_session = messages.iter().all(|message| {
            is_agent_host_usage_message(message) && message.session_id == first.session_id
        });
        if !single_session {
            return None;
        }
        let total = messages
            .iter()
            .fold(0i64, |total, m| total.saturating_add(m.tokens.total()));
        let per_turn = !messages
            .iter()
            .any(|m| is_agent_host_session_rollup(m) || is_agent_host_session_gap(m));
        let latest = messages.iter().map(|m| m.timestamp).max().unwrap_or(0);
        let calls = messages
            .iter()
            .map(|m| i64::from(m.message_count.max(0)))
            .sum::<i64>();
        Some((
            first.session_id.to_string(),
            (
                total,
                first.grok_snapshot_updated_at,
                per_turn,
                latest,
                calls,
            ),
        ))
    };

    let ranks: Vec<Option<(String, SnapshotRank)>> =
        files.iter().map(|messages| snapshot(messages)).collect();
    let mut newest: HashMap<&str, (SnapshotRank, usize)> = HashMap::new();
    for (file_idx, rank) in ranks.iter().enumerate() {
        let Some((session_id, rank)) = rank else {
            continue;
        };
        match newest.entry(session_id.as_str()) {
            std::collections::hash_map::Entry::Vacant(entry) => {
                entry.insert((*rank, file_idx));
            }
            std::collections::hash_map::Entry::Occupied(mut entry) => {
                if *rank > entry.get().0 {
                    entry.insert((*rank, file_idx));
                }
            }
        }
    }
    let selected: HashSet<usize> = newest.values().map(|(_, file_idx)| *file_idx).collect();

    files
        .into_iter()
        .zip(&ranks)
        .enumerate()
        .filter(|(file_idx, (_, rank))| rank.is_none() || selected.contains(file_idx))
        .flat_map(|(_, (messages, _))| messages)
        .collect()
}

fn grok_row_completeness_rank(message: &UnifiedMessage) -> (i64, i32, bool, bool, bool, i64) {
    (
        message.tokens.total(),
        message.message_count.max(0),
        message.has_authoritative_cost(),
        message.model_id != UNKNOWN_MODEL,
        message.workspace_key.is_some(),
        message.timestamp,
    )
}

fn merge_duplicate_grok_message(existing: &mut UnifiedMessage, candidate: UnifiedMessage) {
    let (winner, loser) =
        if grok_row_completeness_rank(&candidate) > grok_row_completeness_rank(existing) {
            let prev = std::mem::replace(existing, candidate);
            (existing, prev)
        } else {
            (existing, candidate)
        };
    if !winner.has_authoritative_cost() && loser.has_authoritative_cost() {
        winner.cost = loser.cost;
        winner.mark_provider_reported_cost();
    }
    if winner.model_id == UNKNOWN_MODEL
        && !winner.model_attribution_conflicted
        && loser.model_id != UNKNOWN_MODEL
        && !loser.model_attribution_conflicted
    {
        winner.model_id = loser.model_id;
    }
    if winner.workspace_key.is_none() && loser.workspace_key.is_some() {
        winner.workspace_key = loser.workspace_key;
        winner.workspace_label = loser.workspace_label;
    }
    if winner.duration_ms.is_none() && loser.duration_ms.is_some() {
        winner.duration_ms = loser.duration_ms;
    }
}

/// Deduplicates Grok rows sharing a `dedup_key` across mirrored roots
/// (for example `~/.grok` and a backup under `extraScanPaths.grok`), merging
/// same-key rows by completeness and provider-reported cost so a stale or
/// partial copy scanned first never drops tokens, calls, model attribution, or
/// billed cost from a richer copy.
pub fn deduplicate_grok_messages(messages: Vec<UnifiedMessage>) -> Vec<UnifiedMessage> {
    let mut deduped: Vec<UnifiedMessage> = Vec::with_capacity(messages.len());
    let mut seen: HashMap<String, usize> = HashMap::with_capacity(messages.len());
    for message in messages {
        if let Some(key) = message.dedup_key.as_deref() {
            if let Some(&index) = seen.get(key) {
                merge_duplicate_grok_message(&mut deduped[index], message);
                continue;
            }
            seen.insert(key.to_string(), deduped.len());
        }
        deduped.push(message);
    }
    deduped
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum AgentHostUnitKind {
    Turn,
    Session,
    SessionGap,
}

struct AgentHostUnit {
    kind: AgentHostUnitKind,
    started_only: bool,
    unbounded_clock: bool,
    rows: Vec<usize>,
    tokens: TokenBreakdown,
    calls: usize,
    timestamp: i64,
}

impl AgentHostUnit {
    fn rollup_cutoff(&self) -> Option<i64> {
        (self.kind != AgentHostUnitKind::Turn && !self.unbounded_clock).then_some(self.timestamp)
    }
}

fn build_agent_host_units(messages: &[UnifiedMessage]) -> Vec<AgentHostUnit> {
    let mut units: Vec<AgentHostUnit> = Vec::new();
    let mut turn_groups: HashMap<(crate::sessions::SharedStr, String), usize> = HashMap::new();
    let mut session_groups: HashMap<crate::sessions::SharedStr, usize> = HashMap::new();

    for (index, message) in messages
        .iter()
        .enumerate()
        .filter(|(_, message)| is_agent_host_usage_message(message))
    {
        let calls = message.message_count.max(0) as usize;
        if let Some((turn_key, started_only)) = agent_host_turn_key(message) {
            let group_key = (message.session_id.clone(), turn_key.to_string());
            if let Some(&unit_idx) = turn_groups.get(&group_key) {
                let unit = &mut units[unit_idx];
                unit.rows.push(index);
                add_token_breakdown(&mut unit.tokens, &message.tokens);
                unit.calls = unit.calls.saturating_add(calls);
                unit.timestamp = unit.timestamp.max(message.timestamp);
                unit.started_only &= started_only;
            } else {
                let unit_idx = units.len();
                units.push(AgentHostUnit {
                    kind: AgentHostUnitKind::Turn,
                    started_only,
                    unbounded_clock: false,
                    rows: vec![index],
                    tokens: message.tokens.clone(),
                    calls,
                    timestamp: message.timestamp,
                });
                turn_groups.insert(group_key, unit_idx);
            }
        } else if is_agent_host_session_rollup(message) {
            let unbounded_clock = is_agent_host_unbounded_rollup(message);
            if let Some(&unit_idx) = session_groups.get(&message.session_id) {
                let unit = &mut units[unit_idx];
                unit.rows.push(index);
                add_token_breakdown(&mut unit.tokens, &message.tokens);
                unit.calls = unit.calls.saturating_add(calls);
                unit.timestamp = unit.timestamp.max(message.timestamp);
                unit.unbounded_clock &= unbounded_clock;
            } else {
                let unit_idx = units.len();
                units.push(AgentHostUnit {
                    kind: AgentHostUnitKind::Session,
                    started_only: false,
                    unbounded_clock,
                    rows: vec![index],
                    tokens: message.tokens.clone(),
                    calls,
                    timestamp: message.timestamp,
                });
                session_groups.insert(message.session_id.clone(), unit_idx);
            }
        } else {
            let kind = if is_agent_host_session_gap(message) {
                AgentHostUnitKind::SessionGap
            } else {
                AgentHostUnitKind::Turn
            };
            units.push(AgentHostUnit {
                kind,
                started_only: false,
                unbounded_clock: is_agent_host_unbounded_rollup(message),
                rows: vec![index],
                tokens: message.tokens.clone(),
                calls,
                timestamp: message.timestamp,
            });
        }
    }

    units
}

fn agent_host_unit_model<'a>(
    messages: &'a [UnifiedMessage],
    unit: &AgentHostUnit,
) -> Option<&'a str> {
    (unit.rows.len() == 1).then(|| messages[unit.rows[0]].model_id.as_str())
}

/// The model of a single-model agent-host unit, unless it is unknown.
fn agent_host_unit_known_model(
    messages: &[UnifiedMessage],
    unit: &AgentHostUnit,
) -> Option<crate::sessions::SharedStr> {
    (unit.rows.len() == 1)
        .then(|| &messages[unit.rows[0]].model_id)
        .filter(|model_id| *model_id != UNKNOWN_MODEL)
        .cloned()
}

fn deduplicate_legacy_against_agent_host(
    messages: &mut [UnifiedMessage],
    ah_units: &[AgentHostUnit],
    keep: &mut [bool],
) {
    let surviving_units: Vec<usize> = ah_units
        .iter()
        .enumerate()
        .filter_map(|(unit_idx, unit)| unit.rows.iter().all(|&row| keep[row]).then_some(unit_idx))
        .collect();
    if surviving_units.is_empty() {
        return;
    }

    let mut ah_by_aggregate: HashMap<GrokAggregateCoverageKey, Vec<usize>> = HashMap::new();
    let mut ah_by_activity: HashMap<(crate::sessions::SharedStr, i64, i64), Vec<usize>> =
        HashMap::new();

    for &unit_idx in &surviving_units {
        let unit = &ah_units[unit_idx];
        let session_id = &messages[unit.rows[0]].session_id;
        let agg = aggregate_coverage_key(session_id, &unit.tokens, unit.calls);
        ah_by_aggregate.entry(agg).or_default().push(unit_idx);
        if unit.rows.len() == 1 {
            ah_by_activity
                .entry((session_id.clone(), unit.timestamp, unit.tokens.total()))
                .or_default()
                .push(unit_idx);
        }
    }

    let mut ah_consumed = vec![false; ah_units.len()];
    let mut transfers: Vec<(Vec<usize>, f64)> = Vec::new();

    #[derive(PartialEq, Eq, PartialOrd, Ord)]
    struct LegacyAgentHostMatch {
        model_mismatch: bool,
        timestamp_diff: u64,
        unit_timestamp: i64,
        legacy_timestamp: i64,
        unit_key: String,
        legacy_key: String,
        unit_idx: usize,
        legacy_idx: usize,
    }

    // Match surviving structured legacy usage records and multi-call aggregates
    // against surviving agent-host units by full token signature and call count,
    // preferring compatible models first and closest timestamps next with
    // deterministic dedup-key tie-breaking.
    let mut candidate_pairs: Vec<LegacyAgentHostMatch> = Vec::new();
    for (legacy_idx, msg) in messages.iter().enumerate() {
        if !keep[legacy_idx] || is_unified_log_message(msg) || is_agent_host_usage_message(msg) {
            continue;
        }
        if msg.message_count <= 1 && !is_legacy_usage_message(msg) {
            continue;
        }
        let agg = aggregate_coverage_key(
            &msg.session_id,
            &msg.tokens,
            msg.message_count.max(0) as usize,
        );
        let Some(unit_indices) = ah_by_aggregate.get(&agg) else {
            continue;
        };
        let legacy_key = msg.dedup_key.clone().unwrap_or_default();
        for &unit_idx in unit_indices {
            let unit = &ah_units[unit_idx];
            if unit
                .rollup_cutoff()
                .is_some_and(|max_ts| msg.timestamp > max_ts)
            {
                continue;
            }
            let model_mismatch = agent_host_unit_model(messages, unit)
                .is_some_and(|model| !models_compatible(model, &msg.model_id));
            let unit_key = messages[unit.rows[0]].dedup_key.clone().unwrap_or_default();
            candidate_pairs.push(LegacyAgentHostMatch {
                model_mismatch,
                timestamp_diff: unit.timestamp.abs_diff(msg.timestamp),
                unit_timestamp: unit.timestamp,
                legacy_timestamp: msg.timestamp,
                unit_key,
                legacy_key: legacy_key.clone(),
                unit_idx,
                legacy_idx,
            });
        }
    }
    candidate_pairs.sort_unstable();

    for pair in candidate_pairs {
        if !keep[pair.legacy_idx] || ah_consumed[pair.unit_idx] {
            continue;
        }
        keep[pair.legacy_idx] = false;
        ah_consumed[pair.unit_idx] = true;
        if messages[pair.legacy_idx].has_authoritative_cost() {
            transfers.push((
                ah_units[pair.unit_idx].rows.clone(),
                messages[pair.legacy_idx].cost,
            ));
        }
    }

    // If a coarse session-level rollup (`:session:` or `:session-gap`) was not
    // matched to a single legacy row, check whether the session's remaining
    // per-turn legacy usage records sum to its exact breakdown and call count.
    // Keep the richer per-turn legacy records and drop the coarse rollup.
    let mut rollup_transfers = PendingCostTransfers::default();
    for &unit_idx in &surviving_units {
        if ah_consumed[unit_idx] {
            continue;
        }
        let unit = &ah_units[unit_idx];
        if !matches!(
            unit.kind,
            AgentHostUnitKind::Session | AgentHostUnitKind::SessionGap
        ) {
            continue;
        }
        let session_id = &messages[unit.rows[0]].session_id;
        let max_ts = unit.rollup_cutoff();
        let mut legacy_rows = Vec::new();
        let mut legacy_tokens = TokenBreakdown::default();
        let mut legacy_calls = 0usize;
        for (legacy_idx, msg) in messages.iter().enumerate() {
            if !keep[legacy_idx]
                || msg.session_id != *session_id
                || !is_legacy_usage_message(msg)
                || max_ts.is_some_and(|max| msg.timestamp > max)
            {
                continue;
            }
            add_token_breakdown(&mut legacy_tokens, &msg.tokens);
            legacy_calls = legacy_calls.saturating_add(msg.message_count.max(0) as usize);
            legacy_rows.push(legacy_idx);
        }
        if legacy_rows.len() >= 2 && legacy_tokens == unit.tokens && legacy_calls == unit.calls {
            for &row in &unit.rows {
                keep[row] = false;
            }
            ah_consumed[unit_idx] = true;
            rollup_transfers.queue_unit(messages, &unit.rows, &legacy_rows);
            continue;
        }

        // Otherwise the legacy records that fit inside the rollup are covered
        // by it; keep them and only the rollup's uncovered remainder.
        let session_id = session_id.clone();
        let claimed = claim_legacy_rows_within(
            messages,
            keep,
            &session_id,
            &unit.tokens,
            unit.calls,
            max_ts,
        );
        if claimed.is_empty() {
            continue;
        }
        let rollup_rows = unit.rows.clone();
        let fully_priced = rollup_rows
            .iter()
            .all(|&row| messages[row].has_authoritative_cost());
        let (moved, borrowed_cross_model) =
            shrink_agent_host_rollup(messages, &rollup_rows, &claimed, keep);
        rollup_transfers.queue(
            messages,
            &moved,
            fully_priced,
            !borrowed_cross_model,
            &claimed,
        );
        if rollup_rows.iter().all(|&row| !keep[row]) {
            ah_consumed[unit_idx] = true;
        }
    }

    // Build fallback timestamp counts only from agent-host units that are still
    // kept after session-rollup drops, incrementing once per logical turn.
    let mut ah_fallback_timestamps: HashMap<(crate::sessions::SharedStr, i64), usize> =
        HashMap::new();
    for &unit_idx in &surviving_units {
        let unit = &ah_units[unit_idx];
        if !unit.rows.iter().all(|&row| keep[row]) {
            continue;
        }
        let session_id = &messages[unit.rows[0]].session_id;
        *ah_fallback_timestamps
            .entry((session_id.clone(), unit.timestamp))
            .or_insert(0usize) += 1;
    }

    // Counter fallback and non-usage rows lack a per-bucket token breakdown.
    // Match exact-activity hits first (decrementing fallback coverage when a
    // fallback row claims a unit so one agent-host turn cannot suppress two
    // fallback rows in either input order), then match remaining fallback rows
    // by timestamp.
    for (legacy_idx, msg) in messages.iter().enumerate() {
        if !keep[legacy_idx]
            || is_unified_log_message(msg)
            || is_agent_host_usage_message(msg)
            || is_legacy_usage_message(msg)
        {
            continue;
        }
        let key = (msg.session_id.clone(), msg.timestamp, msg.tokens.total());
        if let Some(&unit_idx) = ah_by_activity.get(&key).and_then(|indices| {
            indices
                .iter()
                .find(|&&unit_idx| {
                    !ah_consumed[unit_idx]
                        && ah_units[unit_idx].rows.iter().all(|&row| keep[row])
                        && agent_host_unit_model(messages, &ah_units[unit_idx])
                            .is_none_or(|model| models_compatible(model, &msg.model_id))
                })
                .or_else(|| {
                    indices.iter().find(|&&unit_idx| {
                        !ah_consumed[unit_idx]
                            && ah_units[unit_idx].rows.iter().all(|&row| keep[row])
                    })
                })
        }) {
            ah_consumed[unit_idx] = true;
            keep[legacy_idx] = false;
            if is_legacy_counter_fallback_message(msg) {
                consume_count(
                    &mut ah_fallback_timestamps,
                    &(msg.session_id.clone(), msg.timestamp),
                );
            }
            if msg.has_authoritative_cost() {
                transfers.push((ah_units[unit_idx].rows.clone(), msg.cost));
            }
        }
    }

    for (legacy_idx, msg) in messages.iter().enumerate() {
        if !keep[legacy_idx] || !is_legacy_counter_fallback_message(msg) {
            continue;
        }
        if consume_count(
            &mut ah_fallback_timestamps,
            &(msg.session_id.clone(), msg.timestamp),
        ) {
            keep[legacy_idx] = false;
        }
    }

    for (rows, reported) in transfers {
        transfer_reported_cost_fill_missing(messages, &rows, reported);
    }
    for (model_id, rows, reported) in rollup_transfers.exact_per_model {
        transfer_reported_model_cost(messages, &model_id, &rows, reported);
    }
    for (rows, reported) in rollup_transfers.full {
        transfer_reported_cost_fill_missing(messages, &rows, reported);
    }
    for (model_id, rows, reported) in rollup_transfers.partial_per_model {
        transfer_reported_model_cost(messages, &model_id, &rows, reported);
    }
}

/// Uses the richer, per-inference unified log for sessions it covers, and
/// deduplicates remaining legacy `updates.jsonl` rows against agent-host
/// `usage.json` rows when both represent the same turn. Uncovered activity from
/// every source is retained so partially migrated or partially unified sessions
/// never lose history.
pub fn prefer_unified_log_messages(messages: Vec<UnifiedMessage>) -> Vec<UnifiedMessage> {
    prefer_unified_log_messages_with_estimates(messages, |_| {})
}

/// Like [`prefer_unified_log_messages`], and calls `estimate` on each unified
/// row (and unpriced agent-host row) after its model is attributed, so a
/// covered lower-priority row's provider-reported cost can be split by
/// list-price estimates. Rows left at zero cost split it by token count
/// instead.
pub fn prefer_unified_log_messages_with_estimates(
    messages: Vec<UnifiedMessage>,
    mut estimate: impl FnMut(&mut UnifiedMessage),
) -> Vec<UnifiedMessage> {
    let mut messages = messages;

    let has_unified = messages.iter().any(is_unified_log_message);
    let has_agent_host = messages.iter().any(is_agent_host_usage_message);
    let has_legacy = messages
        .iter()
        .any(|message| !is_unified_log_message(message) && !is_agent_host_usage_message(message));

    if !has_unified && !(has_agent_host && has_legacy) {
        return messages;
    }

    // Group agent-host turn and session rows before model attribution can
    // replace `UNKNOWN_MODEL` on a row whose dedup key still ends with the
    // original model suffix.
    let mut ah_units = if has_agent_host {
        build_agent_host_units(&messages)
    } else {
        Vec::new()
    };

    let mut legacy_models = HashMap::new();
    let mut legacy_workspaces = HashMap::new();
    for message in messages
        .iter()
        .filter(|message| !is_unified_log_message(message))
    {
        if message.model_id != UNKNOWN_MODEL {
            match legacy_models.entry(message.session_id.clone()) {
                std::collections::hash_map::Entry::Vacant(entry) => {
                    entry.insert(Some(message.model_id.clone()));
                }
                std::collections::hash_map::Entry::Occupied(mut entry) => {
                    if entry.get().as_ref() != Some(&message.model_id) {
                        entry.insert(None);
                    }
                }
            }
        }

        let workspace = (
            message.workspace_key.clone(),
            message.workspace_label.clone(),
        );
        if workspace == (None, None) {
            continue;
        }

        match legacy_workspaces.entry(message.session_id.clone()) {
            std::collections::hash_map::Entry::Vacant(entry) => {
                entry.insert(Some(workspace));
            }
            std::collections::hash_map::Entry::Occupied(mut entry) => {
                if entry.get().as_ref() != Some(&workspace) {
                    entry.insert(None);
                }
            }
        }
    }

    for message in messages
        .iter_mut()
        .filter(|message| is_unified_log_message(message) || is_agent_host_usage_message(message))
    {
        if message.model_id == UNKNOWN_MODEL && !message.model_attribution_conflicted {
            if let Some(Some(model_id)) = legacy_models.get(&message.session_id) {
                message.model_id = model_id.clone();
            }
        }
        if message.workspace_key.is_none() && message.workspace_label.is_none() {
            if let Some(Some((workspace_key, workspace_label))) =
                legacy_workspaces.get(&message.session_id)
            {
                message.set_workspace(workspace_key.clone(), workspace_label.clone());
            }
        }
        if is_unified_log_message(message) || !message.has_authoritative_cost() {
            estimate(message);
        }
    }

    let mut keep = vec![true; messages.len()];

    if has_unified {
        // Deduplicate agent-host and legacy lanes against unified turns first
        // with independent per-lane claim tracking so a unified turn claims
        // both its agent-host and legacy records without either lower lane
        // swallowing unrelated turns from the other.
        let unified_coverage = unified_turn_coverage(&messages);
        let mut covered_activity: HashMap<_, Vec<usize>> = HashMap::new();
        let mut covered_fallback_timestamps = HashMap::new();
        for (index, message) in messages
            .iter()
            .enumerate()
            .filter(|(_, message)| is_unified_log_message(message))
        {
            // Legacy and agent-host rows retain their completion clock.
            // Reconstruct the unified source clock so start anchoring does not
            // change overlap selection.
            let source_timestamp = message
                .timestamp
                .saturating_add(message.duration_ms.unwrap_or(0));
            covered_activity
                .entry((
                    message.session_id.clone(),
                    source_timestamp,
                    message.tokens.total(),
                ))
                .or_default()
                .push(index);
            *covered_fallback_timestamps
                .entry((message.session_id.clone(), source_timestamp))
                .or_insert(0usize) += 1;
        }

        let mut ah_turn_transfers = PendingCostTransfers::default();
        let mut ah_session_transfers = PendingCostTransfers::default();
        if has_agent_host {
            let mut consumed_ah = vec![false; messages.len()];
            let mut in_complete_unified_turn = vec![false; messages.len()];
            for turns in unified_coverage.by_session.values() {
                for (_, rows) in turns {
                    for &row in rows {
                        in_complete_unified_turn[row] = true;
                    }
                }
            }
            let mut clipped_activity: HashMap<_, Vec<usize>> = HashMap::new();
            for (index, message) in messages.iter().enumerate().filter(|(idx, message)| {
                is_unified_log_message(message) && !in_complete_unified_turn[*idx]
            }) {
                let source_timestamp = message
                    .timestamp
                    .saturating_add(message.duration_ms.unwrap_or(0));
                clipped_activity
                    .entry((
                        message.session_id.clone(),
                        source_timestamp,
                        message.tokens.total(),
                    ))
                    .or_default()
                    .push(index);
            }

            let mut ah_order: Vec<usize> = (0..ah_units.len()).collect();
            ah_order.sort_by(|&a, &b| {
                let ua = &ah_units[a];
                let ub = &ah_units[b];
                let ka = messages[ua.rows[0]].dedup_key.as_deref().unwrap_or("");
                let kb = messages[ub.rows[0]].dedup_key.as_deref().unwrap_or("");
                (ua.kind, ua.timestamp, ka).cmp(&(ub.kind, ub.timestamp, kb))
            });

            let mut ah_unit_covered = vec![false; ah_units.len()];
            // Unified rows that replace a single-model agent-host turn take
            // that model when the log itself could not attribute one (for
            // example in a session that switched models between turns).
            let mut model_carryover: Vec<(Vec<usize>, crate::sessions::SharedStr)> = Vec::new();

            // Pass 1a: match per-turn agent-host units against complete unified
            // turns first so single-call exact-timestamp fallbacks cannot steal
            // sub-calls from a multi-call unified turn.
            for &unit_idx in &ah_order {
                let unit = &ah_units[unit_idx];
                if unit.kind != AgentHostUnitKind::Turn {
                    continue;
                }
                let session_id = &messages[unit.rows[0]].session_id;
                let aggregate_key = aggregate_coverage_key(session_id, &unit.tokens, unit.calls);
                let covering_rows = if unit.started_only {
                    claim_unified_turn_at_or_after(
                        unified_coverage.by_aggregate.get(&aggregate_key),
                        &messages,
                        &mut consumed_ah,
                        unit.timestamp,
                    )
                } else {
                    claim_unified_turn(
                        unified_coverage.by_aggregate.get(&aggregate_key),
                        &messages,
                        &mut consumed_ah,
                        Some(unit.timestamp),
                    )
                };
                if let Some(rows) = covering_rows {
                    ah_unit_covered[unit_idx] = true;
                    for &row in &unit.rows {
                        keep[row] = false;
                    }
                    ah_turn_transfers.queue_unit(&messages, &unit.rows, &rows);
                    if let Some(model) = agent_host_unit_known_model(&messages, unit) {
                        model_carryover.push((rows, model));
                    }
                }
            }

            // Pass 1b: match remaining single-call agent-host turns against
            // clipped mid-turn unified rows (never stealing sub-calls from a
            // complete unified turn).
            for &unit_idx in &ah_order {
                if ah_unit_covered[unit_idx] {
                    continue;
                }
                let unit = &ah_units[unit_idx];
                if unit.kind != AgentHostUnitKind::Turn || unit.rows.len() != 1 || unit.calls != 1 {
                    continue;
                }
                let session_id = &messages[unit.rows[0]].session_id;
                let key = (session_id.clone(), unit.timestamp, unit.tokens.total());
                if let Some(row) = claim_compatible_unified_row(
                    clipped_activity.get(&key),
                    &messages,
                    &mut consumed_ah,
                    &unit.tokens,
                    agent_host_unit_model(&messages, unit),
                ) {
                    ah_unit_covered[unit_idx] = true;
                    keep[unit.rows[0]] = false;
                    ah_turn_transfers.queue_unit(&messages, &unit.rows, &[row]);
                    if let Some(model) = agent_host_unit_known_model(&messages, unit) {
                        model_carryover.push((vec![row], model));
                    }
                }
            }

            // Pass 1c: match session-level rollups (`:session:` / `:session-gap`)
            // against remaining unconsumed unified turns: one exactly matching
            // turn, or all remaining session turns summing to it exactly.
            // Otherwise the turns that fit inside the rollup are covered by
            // it, and only the uncovered remainder of the rollup is kept.
            for &unit_idx in &ah_order {
                let unit = &ah_units[unit_idx];
                if !matches!(
                    unit.kind,
                    AgentHostUnitKind::Session | AgentHostUnitKind::SessionGap
                ) {
                    continue;
                }
                let session_id = messages[unit.rows[0]].session_id.clone();
                let max_start_ts = unit.rollup_cutoff();
                let aggregate_key = aggregate_coverage_key(&session_id, &unit.tokens, unit.calls);
                let exact_rows = claim_unified_turn(
                    unified_coverage.by_aggregate.get(&aggregate_key),
                    &messages,
                    &mut consumed_ah,
                    max_start_ts,
                )
                .or_else(|| {
                    claim_unified_session_turns(
                        &unified_coverage.by_session,
                        &messages,
                        &session_id,
                        &mut consumed_ah,
                        &unit.tokens,
                        unit.calls,
                        max_start_ts,
                    )
                });
                if let Some(rows) = exact_rows {
                    for &row in &unit.rows {
                        keep[row] = false;
                    }
                    ah_session_transfers.queue_unit(&messages, &unit.rows, &rows);
                    if let Some(model) = agent_host_unit_known_model(&messages, unit) {
                        model_carryover.push((rows, model));
                    }
                    continue;
                }

                let claimed = claim_unified_session_turns_within(
                    &unified_coverage.by_session,
                    &messages,
                    &session_id,
                    &mut consumed_ah,
                    &unit.tokens,
                    unit.calls,
                    max_start_ts,
                );
                if claimed.is_empty() {
                    continue;
                }
                let rollup_rows = unit.rows.clone();
                let known_model = agent_host_unit_known_model(&messages, unit);
                let fully_priced = rollup_rows
                    .iter()
                    .all(|&row| messages[row].has_authoritative_cost());
                let (moved, borrowed_cross_model) =
                    shrink_agent_host_rollup(&mut messages, &rollup_rows, &claimed, &mut keep);
                ah_session_transfers.queue(
                    &messages,
                    &moved,
                    fully_priced,
                    !borrowed_cross_model,
                    &claimed,
                );
                if let Some(model) = known_model {
                    model_carryover.push((claimed, model));
                }

                // Keep the shrunken unit current for legacy deduplication.
                let remaining_rows: Vec<usize> =
                    rollup_rows.into_iter().filter(|&row| keep[row]).collect();
                if remaining_rows.is_empty() {
                    continue;
                }
                let mut tokens = TokenBreakdown::default();
                let mut calls = 0usize;
                for &row in &remaining_rows {
                    add_token_breakdown(&mut tokens, &messages[row].tokens);
                    calls = calls.saturating_add(messages[row].message_count.max(0) as usize);
                    if !messages[row].has_authoritative_cost() {
                        estimate(&mut messages[row]);
                    }
                }
                let unit = &mut ah_units[unit_idx];
                unit.rows = remaining_rows;
                unit.tokens = tokens;
                unit.calls = calls;
            }

            for (rows, model_id) in model_carryover {
                for row in rows {
                    let message = &mut messages[row];
                    if message.model_id == UNKNOWN_MODEL && !message.model_attribution_conflicted {
                        message.model_id = model_id.clone();
                        if !message.has_authoritative_cost() {
                            estimate(message);
                        }
                    }
                }
            }
        }

        let mut legacy_transfers: Vec<(Vec<usize>, f64)> = Vec::new();
        if has_legacy {
            let mut consumed_legacy = vec![false; messages.len()];
            for (index, message) in messages.iter().enumerate() {
                if is_unified_log_message(message) || is_agent_host_usage_message(message) {
                    continue;
                }

                let aggregate_key = aggregate_coverage_key(
                    &message.session_id,
                    &message.tokens,
                    message.message_count.max(0) as usize,
                );
                // A `turn_completed` usage record and the unified log's
                // `inference_done` rows are written at different moments of the
                // same turn, so their clocks never agree exactly. Match a usage
                // record by its complete token breakdown and call count
                // instead, for single-call turns as well as multi-call ones,
                // against a turn that started before the record was written.
                let is_usage_record = is_legacy_usage_message(message);
                let mut covering_rows = if message.message_count > 1 || is_usage_record {
                    claim_unified_turn(
                        unified_coverage.by_aggregate.get(&aggregate_key),
                        &messages,
                        &mut consumed_legacy,
                        is_usage_record.then_some(message.timestamp),
                    )
                } else {
                    None
                };
                if covering_rows.is_none() {
                    let key = (
                        message.session_id.clone(),
                        message.timestamp,
                        message.tokens.total(),
                    );
                    covering_rows =
                        claim_unified_row(covered_activity.get(&key), &mut consumed_legacy)
                            .map(|row| vec![row]);
                }
                let covered = covering_rows.is_some()
                    || (is_legacy_fallback_message(message)
                        && consume_count(
                            &mut covered_fallback_timestamps,
                            &(message.session_id.clone(), message.timestamp),
                        ));
                if covered {
                    keep[index] = false;
                    if let Some(rows) = covering_rows.filter(|_| message.has_authoritative_cost()) {
                        legacy_transfers.push((rows, message.cost));
                    }
                }
            }
        }

        // Prefer per-turn agent-host reported cost first (trustworthy per-model
        // prices before unit totals so exact per-model bills, including $0.00,
        // land on matching unified rows), then per-turn legacy reported cost
        // (filling in when agent-host omits or only partially reports cost),
        // then session-level agent-host rollups filling any remaining unpriced
        // rows of a multi-turn session. Partly priced multi-model agent-host
        // units come last, placing each trustworthy priced model's cost on
        // still-unpriced rows of the same model.
        for (model_id, rows, reported) in ah_turn_transfers.exact_per_model {
            transfer_reported_model_cost(&mut messages, &model_id, &rows, reported);
        }
        for (rows, reported) in ah_turn_transfers.full.into_iter().chain(legacy_transfers) {
            transfer_reported_cost_fill_missing(&mut messages, &rows, reported);
        }
        for (model_id, rows, reported) in ah_session_transfers.exact_per_model {
            transfer_reported_model_cost(&mut messages, &model_id, &rows, reported);
        }
        for (rows, reported) in ah_session_transfers.full {
            transfer_reported_cost_fill_missing(&mut messages, &rows, reported);
        }
        for (model_id, rows, reported) in ah_turn_transfers
            .partial_per_model
            .into_iter()
            .chain(ah_session_transfers.partial_per_model)
        {
            transfer_reported_model_cost(&mut messages, &model_id, &rows, reported);
        }
    }

    if has_agent_host && has_legacy {
        deduplicate_legacy_against_agent_host(&mut messages, &ah_units, &mut keep);
    }

    messages
        .into_iter()
        .zip(keep)
        .filter_map(|(message, keep)| keep.then_some(message))
        .collect()
}

fn consume_count<K: Eq + std::hash::Hash>(counts: &mut HashMap<K, usize>, key: &K) -> bool {
    counts.get_mut(key).is_some_and(|count| {
        if *count == 0 {
            false
        } else {
            *count -= 1;
            true
        }
    })
}

fn agent_host_turn_key(message: &UnifiedMessage) -> Option<(&str, bool)> {
    let rest = message
        .dedup_key
        .as_deref()?
        .strip_prefix(AGENT_HOST_USAGE_DEDUP_PREFIX)?
        .strip_prefix(message.session_id.as_str())?;
    let (after_segment, started_only) = if let Some(s) = rest
        .strip_prefix(":turn:")
        .or_else(|| rest.strip_prefix(":turn-split:"))
    {
        (s, false)
    } else {
        let s = rest
            .strip_prefix(":turn-started:")
            .or_else(|| rest.strip_prefix(":turn-started-split:"))?;
        (s, true)
    };
    let turn_key = after_segment
        .strip_suffix(message.model_id.as_str())?
        .strip_suffix(':')?;
    Some((turn_key, started_only))
}

fn is_agent_host_session_rollup(message: &UnifiedMessage) -> bool {
    message
        .dedup_key
        .as_deref()
        .and_then(|key| key.strip_prefix(AGENT_HOST_USAGE_DEDUP_PREFIX))
        .and_then(|rest| rest.strip_prefix(message.session_id.as_str()))
        .is_some_and(|rest| {
            rest.starts_with(":session:")
                || rest.starts_with(":session-split:")
                || rest.starts_with(":session-unbounded:")
                || rest.starts_with(":session-unbounded-split:")
        })
}

fn is_agent_host_session_gap(message: &UnifiedMessage) -> bool {
    message
        .dedup_key
        .as_deref()
        .and_then(|key| key.strip_prefix(AGENT_HOST_USAGE_DEDUP_PREFIX))
        .and_then(|rest| rest.strip_prefix(message.session_id.as_str()))
        .is_some_and(|rest| matches!(rest, ":session-gap" | ":session-gap-unbounded"))
}

fn is_agent_host_unbounded_rollup(message: &UnifiedMessage) -> bool {
    message
        .dedup_key
        .as_deref()
        .and_then(|key| key.strip_prefix(AGENT_HOST_USAGE_DEDUP_PREFIX))
        .and_then(|rest| rest.strip_prefix(message.session_id.as_str()))
        .is_some_and(|rest| {
            rest.starts_with(":session-unbounded:")
                || rest.starts_with(":session-unbounded-split:")
                || rest == ":session-gap-unbounded"
        })
}

fn is_agent_host_split_cost_row(message: &UnifiedMessage) -> bool {
    message
        .dedup_key
        .as_deref()
        .and_then(|key| key.strip_prefix(AGENT_HOST_USAGE_DEDUP_PREFIX))
        .and_then(|rest| rest.strip_prefix(message.session_id.as_str()))
        .is_some_and(|rest| {
            rest.starts_with(":turn-split:")
                || rest.starts_with(":turn-started-split:")
                || rest.starts_with(":session-split:")
                || rest.starts_with(":session-unbounded-split:")
        })
}

fn models_compatible(left: &str, right: &str) -> bool {
    left == right || left == UNKNOWN_MODEL || right == UNKNOWN_MODEL
}

fn is_unified_log_message(message: &UnifiedMessage) -> bool {
    message
        .dedup_key
        .as_deref()
        .is_some_and(|key| key.starts_with(UNIFIED_LOG_DEDUP_PREFIX))
}

/// A legacy `updates.jsonl` row built from a `turn_completed` usage record,
/// as opposed to one reconstructed from cumulative token counters.
fn is_legacy_usage_message(message: &UnifiedMessage) -> bool {
    message.dedup_key.as_deref().is_some_and(|key| {
        key.starts_with("grok:") && (key.contains(":usage:") || key.contains(":prompt:"))
    })
}

fn is_agent_host_usage_message(message: &UnifiedMessage) -> bool {
    message
        .dedup_key
        .as_deref()
        .is_some_and(|key| key.starts_with(AGENT_HOST_USAGE_DEDUP_PREFIX))
}

/// A legacy row the unified-log selector may treat as timestamp-only
/// coverage. This is `main`'s classification, kept unchanged so sessions
/// without agent-host data select exactly as before.
fn is_legacy_fallback_message(message: &UnifiedMessage) -> bool {
    let Some(key) = message.dedup_key.as_deref() else {
        return false;
    };
    key.starts_with("grok:") && !key.contains(":usage:") && !key.ends_with(":signals")
}

/// A legacy row reconstructed from cumulative token counters, which only a
/// timestamp can pair with an agent-host turn. Prompt-keyed rows are usage
/// records with a full breakdown, so the agent-host lane matches them by token
/// signature instead and never drops one just for sharing a timestamp.
fn is_legacy_counter_fallback_message(message: &UnifiedMessage) -> bool {
    is_legacy_fallback_message(message) && !is_legacy_usage_message(message)
}

fn unified_log_process_start_pid(value: &Value) -> Option<i64> {
    if value.get("msg").and_then(Value::as_str) != Some("AuthManager::new") {
        return None;
    }
    required_non_negative_i64(value.get("pid"))
}

fn unified_log_parent_model(value: &Value) -> Option<(i64, String)> {
    let pid = required_non_negative_i64(value.get("pid"))?;
    let context = value.get("ctx")?;
    let model_id = match value.get("msg").and_then(Value::as_str)? {
        "subagent read parent config (live)" => {
            authoritative_model(context.get("session_model_id"))
                .or_else(|| authoritative_model(context.get("parent_model")))
                .or_else(|| authoritative_model(context.get("global_model_id")))
        }
        "subagent model resolved" | "subagent spawn credentials" => {
            authoritative_model(context.get("parent_model"))
        }
        _ => None,
    }?;
    Some((pid, model_id))
}

fn unified_log_model_change(value: &Value) -> Option<(Option<i64>, Option<String>, String)> {
    let pid = match value.get("pid") {
        Some(value) => Some(required_non_negative_i64(Some(value))?),
        None => None,
    };
    let context = value.get("ctx")?;
    let model_id = match value.get("msg").and_then(Value::as_str)? {
        "model changed" => authoritative_model(context.get("model")),
        "model catalog: notifying clients" => authoritative_model(context.get("current_model_id")),
        "backend_search: model switch" => authoritative_model(context.get("new_model"))
            .or_else(|| authoritative_model(context.get("model")))
            .or_else(|| authoritative_model(context.get("current_model_id"))),
        "subagent model resolved" => authoritative_model(context.get("model_id"))
            .or_else(|| authoritative_model(context.get("model"))),
        _ => None,
    }?;

    let session_id =
        extract_string(value.get("sid")).filter(|session_id| !session_id.trim().is_empty());
    (pid.is_some() || session_id.is_some()).then_some((pid, session_id, model_id))
}

fn required_non_negative_i64(value: Option<&Value>) -> Option<i64> {
    extract_i64(value).filter(|value| *value >= 0)
}

fn optional_non_negative_i64(value: Option<&Value>) -> Option<i64> {
    match value {
        Some(value) => required_non_negative_i64(Some(value)),
        None => Some(0),
    }
}

fn unified_log_dedup_key(session_id: &str, value: &Value) -> String {
    let event_id = [
        &["event_id"][..],
        &["eventId"][..],
        &["id"][..],
        &["uuid"][..],
        &["ctx", "event_id"][..],
        &["ctx", "eventId"][..],
        &["ctx", "id"][..],
        &["ctx", "uuid"][..],
    ]
    .into_iter()
    .find_map(|path| {
        get_path(value, path)
            .and_then(|value| extract_string(Some(value)))
            .filter(|id| !id.trim().is_empty())
    });

    let identity = event_id.map_or_else(
        || {
            // Without a source event ID, the complete normalized row is the
            // stable discriminator. Exact duplicate rows still collapse, but
            // rows that happen to share timestamp and token fields do not.
            format!(
                "row:{}",
                serde_json::to_string(value).unwrap_or_else(|_| String::new())
            )
        },
        |event_id| format!("id:{event_id}"),
    );
    format!("{UNIFIED_LOG_DEDUP_PREFIX}{session_id}:{identity}")
}

fn fallback_unified_metadata(session_id: &str, timestamp: i64) -> GrokMetadata {
    GrokMetadata {
        session_id: session_id.to_string(),
        model_id: None,
        timestamp,
        workspace_key: None,
        workspace_label: None,
    }
}

fn read_unified_session_metadata(path: &Path) -> HashMap<String, GrokMetadata> {
    let Some((_, workspaces)) = unified_session_tree(path) else {
        return HashMap::new();
    };

    let mut metadata_by_session = HashMap::new();
    for (workspace_dir, session_dirs) in workspaces {
        let workspace_key = workspace_dir
            .file_name()
            .and_then(|name| name.to_str())
            .map(percent_decode_lossy)
            .and_then(|decoded| normalize_workspace_key(&decoded));
        let workspace_label = workspace_key.as_deref().and_then(workspace_label_from_key);

        for session_dir in session_dirs {
            let Some(session_id) = session_dir
                .file_name()
                .and_then(|name| name.to_str())
                .filter(|id| !id.trim().is_empty())
            else {
                continue;
            };

            let updates_path = session_dir.join("updates.jsonl");
            let metadata = if updates_path.is_file() {
                read_metadata(&updates_path)
            } else {
                let mut metadata =
                    fallback_unified_metadata(session_id, file_modified_timestamp_ms(&session_dir));
                metadata.workspace_key = workspace_key.clone();
                metadata.workspace_label = workspace_label.clone();
                read_summary_metadata(&session_dir.join("summary.json"), &mut metadata);
                read_events_metadata(&session_dir.join("events.jsonl"), &mut metadata);
                read_signals_metadata(&session_dir.join("signals.json"), &mut metadata);
                metadata
            };
            metadata_by_session.insert(session_id.to_string(), metadata);
        }
    }

    if let Some(grok_home) = path.parent().and_then(Path::parent) {
        for session_dir in agent_host_session_dirs(grok_home) {
            let Some(session_id) = session_dir
                .file_name()
                .and_then(|name| name.to_str())
                .map(str::trim)
                .filter(|id| !id.is_empty())
            else {
                continue;
            };
            let entry = metadata_by_session
                .entry(session_id.to_string())
                .or_insert_with(|| {
                    fallback_unified_metadata(session_id, file_modified_timestamp_ms(&session_dir))
                });
            read_agent_host_dir_metadata(&session_dir, entry);
        }
    }

    metadata_by_session
}

fn agent_host_session_dirs(grok_home: &Path) -> Vec<PathBuf> {
    let sessions_root = grok_home.join("agent-host").join("sessions");
    let Ok(entries) = std::fs::read_dir(sessions_root) else {
        return Vec::new();
    };
    let mut dirs = Vec::new();
    for entry in entries.flatten() {
        let session_dir = entry.path();
        if session_dir.is_dir() {
            dirs.push(session_dir);
        }
    }
    dirs.sort_unstable();
    dirs
}

fn unified_session_tree(path: &Path) -> Option<(PathBuf, UnifiedSessionTree)> {
    let grok_home = path.parent().and_then(Path::parent)?;
    let sessions_root = grok_home.join("sessions");
    let mut workspaces = Vec::new();
    let Ok(entries) = std::fs::read_dir(&sessions_root) else {
        return Some((sessions_root, workspaces));
    };

    for entry in entries.flatten() {
        let workspace_dir = entry.path();
        if !workspace_dir.is_dir() {
            continue;
        }
        let mut session_dirs = Vec::new();
        if let Ok(entries) = std::fs::read_dir(&workspace_dir) {
            for entry in entries.flatten() {
                let session_dir = entry.path();
                if session_dir.is_dir() {
                    session_dirs.push(session_dir);
                }
            }
        }
        session_dirs.sort_unstable();
        workspaces.push((workspace_dir, session_dirs));
    }
    workspaces.sort_by(|left, right| left.0.cmp(&right.0));

    Some((sessions_root, workspaces))
}

fn cache_path_suffix(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/")
}

fn non_negative_i64(value: Option<&Value>) -> i64 {
    extract_i64(value).unwrap_or(0).max(0)
}

fn effective_total_from_signals(value: &Value) -> i64 {
    let before = non_negative_i64(value.get("totalTokensBeforeCompaction"));
    let total = non_negative_i64(value.get("totalTokens"));
    match value.get("contextTokensUsed") {
        None => before.saturating_add(total),
        Some(ctx) => total.max(before.saturating_add(non_negative_i64(Some(ctx)))),
    }
}

fn model_id_from_signals(value: &Value) -> Option<String> {
    extract_string(value.get("primaryModelId")).or_else(|| {
        value
            .get("modelsUsed")
            .and_then(|models| models.as_array())
            .and_then(|models| models.first())
            .and_then(|model| extract_string(Some(model)))
    })
}

fn append_signals_reconciliation(
    updates_path: &Path,
    metadata: &GrokMetadata,
    messages: &mut Vec<UnifiedMessage>,
    fallback_model: &str,
) {
    let signals_path = match sibling(updates_path, "signals.json") {
        Some(path) => path,
        None => return,
    };
    let data = match read_file_or_none(&signals_path) {
        Some(data) => data,
        None => return,
    };
    let value: Value = match serde_json::from_slice(&data) {
        Ok(value) => value,
        Err(_) => return,
    };

    let signals_total = effective_total_from_signals(&value);
    if signals_total <= 0 {
        return;
    }

    let updates_total: i64 = messages.iter().map(|message| message.tokens.input).sum();
    let extra = signals_total.saturating_sub(updates_total);
    if extra <= 0 {
        return;
    }

    let model_id = model_id_from_signals(&value)
        .filter(|model| !model.trim().is_empty())
        .or_else(|| metadata.model_id.clone())
        .unwrap_or_else(|| fallback_model.to_string());
    // Anchor the reconciliation delta to the last recorded update activity rather
    // than signals.json's mtime. The mtime advances every time Grok rewrites the
    // rollup for a live session, which would migrate this whole (potentially
    // multi-million-token) extra to a new day on each rescan and retroactively
    // shrink the prior day's total. The last update timestamp only moves when
    // genuine new activity is recorded, so the delta stays put across rescans.
    let timestamp = messages
        .iter()
        .map(|message| message.timestamp)
        .max()
        .unwrap_or(metadata.timestamp);

    let mut message = UnifiedMessage::new_with_dedup(
        CLIENT_ID,
        model_id,
        PROVIDER_ID,
        metadata.session_id.clone(),
        timestamp,
        TokenBreakdown {
            input: extra,
            output: 0,
            cache_read: 0,
            cache_write: 0,
            cache_write_1h: 0,
            reasoning: 0,
        },
        0.0,
        Some(format!("grok:{}:signals", metadata.session_id)),
    );
    message.set_workspace(
        metadata.workspace_key.clone(),
        metadata.workspace_label.clone(),
    );
    messages.push(message);
}

fn read_metadata(path: &Path) -> GrokMetadata {
    let session_dir = path.parent();
    let session_id = session_dir
        .and_then(|dir| dir.file_name())
        .and_then(|name| name.to_str())
        .filter(|id| !id.trim().is_empty())
        .unwrap_or("unknown")
        .to_string();

    let workspace_key = session_dir
        .and_then(|dir| dir.parent())
        .and_then(|workspace_dir| workspace_dir.file_name())
        .and_then(|name| name.to_str())
        .map(percent_decode_lossy)
        .and_then(|decoded| normalize_workspace_key(&decoded));
    let workspace_label = workspace_key.as_deref().and_then(workspace_label_from_key);

    let fallback_timestamp = file_modified_timestamp_ms(path);
    let mut metadata = GrokMetadata {
        session_id,
        model_id: None,
        timestamp: fallback_timestamp,
        workspace_key,
        workspace_label,
    };

    if let Some(summary_path) = sibling(path, "summary.json") {
        read_summary_metadata(&summary_path, &mut metadata);
    }
    if let Some(events_path) = sibling(path, "events.jsonl") {
        read_events_metadata(&events_path, &mut metadata);
    }
    if let Some(signals_path) = sibling(path, "signals.json") {
        read_signals_metadata(&signals_path, &mut metadata);
    }

    metadata
}

fn read_signals_metadata(path: &Path, metadata: &mut GrokMetadata) {
    let Some(data) = read_file_or_none(path) else {
        return;
    };
    let Ok(value) = serde_json::from_slice::<Value>(&data) else {
        return;
    };

    if metadata.model_id.is_none() {
        metadata.model_id = model_id_from_signals(&value);
    }
}

fn read_summary_metadata(path: &Path, metadata: &mut GrokMetadata) {
    let Some(data) = read_file_or_none(path) else {
        return;
    };
    let Ok(value) = serde_json::from_slice::<Value>(&data) else {
        return;
    };

    if metadata.model_id.is_none() {
        metadata.model_id = extract_string(value.get("current_model_id"))
            .or_else(|| extract_string(value.get("model_id")));
    }

    if let Some(timestamp) = value
        .get("updated_at")
        .or_else(|| value.get("created_at"))
        .and_then(parse_timestamp_value)
    {
        metadata.timestamp = timestamp;
    }
}

fn read_events_metadata(path: &Path, metadata: &mut GrokMetadata) {
    let Ok(file) = std::fs::File::open(path) else {
        return;
    };

    for line in lossy_lines(BufReader::new(file)).take(500) {
        let Ok(value) = serde_json::from_str::<Value>(&line) else {
            continue;
        };

        if metadata.model_id.is_none() {
            metadata.model_id = extract_string(value.get("model_id"));
        }
        if metadata.session_id == "unknown" {
            if let Some(session_id) = extract_string(value.get("session_id")) {
                metadata.session_id = session_id;
            }
        }
        if let Some(timestamp) = value.get("ts").and_then(parse_timestamp_value) {
            metadata.timestamp = timestamp;
        }

        if metadata.model_id.is_some() && metadata.session_id != "unknown" {
            break;
        }
    }
}

fn sibling(path: &Path, file_name: &str) -> Option<PathBuf> {
    Some(path.parent()?.join(file_name))
}

fn extract_model_id(value: &Value) -> Option<String> {
    for path in [
        &["params", "update", "_meta", "modelId"][..],
        &["params", "_meta", "modelId"][..],
        &["params", "modelId"][..],
        &["model_id"][..],
        &["modelId"][..],
        &["model"][..],
    ] {
        if let Some(model_id) = get_path(value, path).and_then(|value| extract_string(Some(value)))
        {
            if !model_id.trim().is_empty() {
                return Some(model_id);
            }
        }
    }
    None
}

fn extract_total_tokens(value: &Value) -> Option<i64> {
    for path in [
        &["params", "_meta", "totalTokens"][..],
        &["params", "update", "_meta", "totalTokens"][..],
        &["params", "update", "totalTokens"][..],
        &["params", "totalTokens"][..],
        &["usage", "totalTokens"][..],
        &["totalTokens"][..],
    ] {
        if let Some(total) = get_path(value, path).and_then(|value| extract_i64(Some(value))) {
            return Some(total);
        }
    }
    None
}

fn extract_timestamp_ms(value: &Value) -> Option<i64> {
    for path in [
        &["params", "_meta", "agentTimestampMs"][..],
        &["params", "update", "_meta", "agentTimestampMs"][..],
        &["params", "timestamp"][..],
        &["timestamp"][..],
        &["ts"][..],
    ] {
        if let Some(timestamp) = get_path(value, path).and_then(parse_timestamp_value) {
            return Some(timestamp);
        }
    }
    None
}

fn is_user_message_chunk(value: &Value) -> bool {
    get_path(value, &["params", "update", "sessionUpdate"]).and_then(|value| value.as_str())
        == Some("user_message_chunk")
}

fn get_path<'a>(value: &'a Value, path: &[&str]) -> Option<&'a Value> {
    path.iter()
        .try_fold(value, |current, key| current.get(*key))
}

fn percent_decode_lossy(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut i = 0usize;

    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(high), Some(low)) = (hex_value(bytes[i + 1]), hex_value(bytes[i + 2])) {
                decoded.push((high << 4) | low);
                i += 3;
                continue;
            }
        }

        decoded.push(bytes[i]);
        i += 1;
    }

    String::from_utf8_lossy(&decoded).into_owned()
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::CostSource;

    /// `updates_jsonl` is taken as bytes so fixtures can contain sequences a
    /// `&str` cannot hold (undecodable bytes, a UTF-8 BOM); `&str` and `&String`
    /// still pass through unchanged.
    fn write_fixture(
        updates_jsonl: impl AsRef<[u8]>,
        summary_json: Option<&str>,
        signals_json: Option<&str>,
    ) -> (tempfile::TempDir, PathBuf) {
        let temp = tempfile::TempDir::new().unwrap();
        let session_dir = temp
            .path()
            .join(".grok")
            .join("sessions")
            .join("%2Ftmp%2Fproject")
            .join("session-1");
        std::fs::create_dir_all(&session_dir).unwrap();
        let updates_path = session_dir.join("updates.jsonl");
        std::fs::write(&updates_path, updates_jsonl.as_ref()).unwrap();
        if let Some(summary_json) = summary_json {
            std::fs::write(session_dir.join("summary.json"), summary_json).unwrap();
        }
        if let Some(signals_json) = signals_json {
            std::fs::write(session_dir.join("signals.json"), signals_json).unwrap();
        }
        (temp, updates_path)
    }

    fn usage_line(event_id: &str, timestamp_ms: i64, input: i64, output: i64) -> String {
        format!(
            r#"{{"method":"session/update","params":{{"sessionId":"session-1","update":{{"sessionUpdate":"turn_completed","usage":{{"inputTokens":{input},"outputTokens":{output},"totalTokens":{}}}}},"_meta":{{"eventId":"{event_id}","agentTimestampMs":{timestamp_ms}}}}}}}"#,
            input + output
        )
    }

    fn write_unified_fixture(unified_jsonl: &str) -> (tempfile::TempDir, PathBuf) {
        let temp = tempfile::TempDir::new().unwrap();
        let logs_dir = temp.path().join(".grok/logs");
        std::fs::create_dir_all(&logs_dir).unwrap();
        let path = logs_dir.join("unified.jsonl");
        std::fs::write(&path, unified_jsonl).unwrap();
        (temp, path)
    }

    fn test_message(session_id: &str, dedup_key: &str) -> UnifiedMessage {
        UnifiedMessage::new_with_dedup(
            CLIENT_ID,
            "grok-build",
            PROVIDER_ID,
            session_id,
            1_700_000_000_000,
            TokenBreakdown::default(),
            0.0,
            Some(dedup_key.to_string()),
        )
    }

    #[test]
    fn parses_unified_log_token_breakdown_without_double_counting_reasoning() {
        let (_temp, path) = write_unified_fixture(
            r#"{"ts":"2023-11-14T22:13:19Z","pid":17,"sid":"session-1","msg":"model changed","ctx":{"model":"grok-composer-2.5-fast"}}
{"ts":"2023-11-14T22:13:19Z","pid":17,"msg":"model catalog: notifying clients","ctx":{"current_model_id":"grok-4.5"}}
{"ts":"2023-11-14T22:13:20Z","pid":17,"sid":"session-1","msg":"shell.turn.inference_done","ctx":{"loop_index":1,"prompt_tokens":100,"cached_prompt_tokens":60,"completion_tokens":25,"reasoning_tokens":5}}
{"ts":"2023-11-14T22:13:21Z","pid":17,"sid":"session-1","msg":"shell.turn.inference_done","ctx":{"loop_index":2,"prompt_tokens":80,"cached_prompt_tokens":0,"completion_tokens":12,"reasoning_tokens":0}}
{"ts":"2023-11-14T22:13:20Z","pid":17,"sid":"session-1","msg":"shell.turn.inference_done","ctx":{"loop_index":1,"prompt_tokens":100,"cached_prompt_tokens":60,"completion_tokens":25,"reasoning_tokens":5}}
{"ts":"2023-11-14T22:13:22Z","pid":17,"sid":"session-1","msg":"shell.turn.inference_done","ctx":{"loop_index":3,"prompt_tokens":10,"cached_prompt_tokens":11,"completion_tokens":1,"reasoning_tokens":0}}
{"ts":"2023-11-14T22:13:23Z","pid":17,"sid":"session-1","msg":"shell.turn.inference_done","ctx":{"loop_index":4,"prompt_tokens":10,"cached_prompt_tokens":0,"completion_tokens":1,"reasoning_tokens":2}}"#,
        );

        let messages = parse_grok_unified_log_file(&path);

        assert_eq!(messages.len(), 4);
        assert_eq!(messages[0].client, CLIENT_ID);
        assert_eq!(messages[0].model_id, "grok-composer-2.5-fast");
        assert_eq!(messages[0].session_id, "session-1");
        assert_eq!(messages[0].tokens.input, 40);
        assert_eq!(messages[0].tokens.cache_read, 60);
        assert_eq!(messages[0].tokens.output, 20);
        assert_eq!(messages[0].tokens.reasoning, 5);
        assert_eq!(messages[0].tokens.total(), 125);
        assert_eq!(messages[0].message_count, 1);
        assert!(messages[0].is_turn_start);
        assert_eq!(messages[1].tokens.input, 80);
        assert_eq!(messages[1].tokens.output, 12);
        assert_eq!(messages[1].message_count, 1);
        assert!(!messages[1].is_turn_start);
        assert_eq!(messages[2].tokens.input, 0);
        assert_eq!(messages[2].tokens.cache_read, 10);
        assert_eq!(messages[2].tokens.output, 1);
        assert_eq!(messages[2].tokens.total(), 11);
        assert_eq!(messages[2].message_count, 1);
        assert!(!messages[2].is_turn_start);
        assert_eq!(messages[3].tokens.input, 10);
        assert_eq!(messages[3].tokens.output, 0);
        assert_eq!(messages[3].tokens.reasoning, 1);
        assert_eq!(messages[3].tokens.total(), 11);
        assert_eq!(messages[3].message_count, 1);
        assert!(!messages[3].is_turn_start);
    }

    #[test]
    fn unified_duration_is_start_anchored_and_preserves_legacy_overlap_selection() {
        let mut event = serde_json::json!({
            "ts": "2023-11-14T22:13:20Z", "pid": 17, "sid": "session-1",
            "msg": "shell.turn.inference_done",
            "ctx": { "prompt_tokens": 100, "cached_prompt_tokens": 60,
                "completion_tokens": 25, "reasoning_tokens": 5,
                "model_elapsed_ms": 500, "elapsed_since_turn_start_ms": 90000 }
        });
        let (_temp, path) = write_unified_fixture(&format!("{event}\n"));
        let timed = parse_grok_unified_log_file(&path).remove(0);
        assert_eq!(timed.duration_ms, Some(500));
        assert_eq!(timed.timestamp, 1_699_999_999_500);

        event["ctx"]
            .as_object_mut()
            .unwrap()
            .remove("model_elapsed_ms");
        let (_untimed_temp, untimed_path) = write_unified_fixture(&format!("{event}\n"));
        let untimed = parse_grok_unified_log_file(&untimed_path).remove(0);
        assert_eq!(untimed.duration_ms, None);
        assert_eq!(untimed.timestamp, 1_700_000_000_000);
        assert_eq!(untimed.tokens.total(), 125);

        for (key, extra_input) in [
            ("grok:session-1:usage:0:turn-1", 0),
            ("grok:session-1:0", 1),
        ] {
            let mut legacy = untimed.clone();
            legacy.dedup_key = Some(key.to_string());
            legacy.tokens.input += extra_input;
            assert_eq!(
                prefer_unified_log_messages(vec![legacy, timed.clone()]),
                vec![timed.clone()],
                "{key}"
            );
        }
    }

    #[test]
    fn invalid_unified_timing_keeps_usage_and_its_original_clock() {
        let clock = Some("2023-11-14T22:13:20Z");
        for (clock, duration) in [
            (clock, serde_json::Value::Null),
            (clock, serde_json::json!(0)),
            (clock, serde_json::json!(-1)),
            (clock, serde_json::json!("500")),
            (clock, serde_json::json!(1.5)),
            (clock, serde_json::json!(9223372036854775808u64)),
            (Some("1970-01-01T00:00:00.500Z"), serde_json::json!(500)),
            (None, serde_json::json!(500)),
        ] {
            let mut event = serde_json::json!({
                "pid": 17, "sid": "session-1", "msg": "shell.turn.inference_done",
                "ctx": { "prompt_tokens": 100, "completion_tokens": 25, "model_elapsed_ms": duration }
            });
            if let Some(clock) = clock {
                event["ts"] = serde_json::json!(clock);
            }
            let (_temp, path) = write_unified_fixture(&format!("{event}\n"));
            let messages = parse_grok_unified_log_file(&path);
            assert_eq!(messages.len(), 1, "{event}");
            assert_eq!(messages[0].tokens.total(), 125, "{event}");
            assert_eq!(messages[0].duration_ms, None, "{event}");
            let expected_timestamp = event
                .get("ts")
                .and_then(parse_timestamp_value)
                .unwrap_or_else(|| file_modified_timestamp_ms(&path));
            assert_eq!(messages[0].timestamp, expected_timestamp);
        }
    }

    #[test]
    fn unified_log_keeps_distinct_rows_when_fallback_timestamp_and_tokens_repeat() {
        let (_temp, path) = write_unified_fixture(
            r#"{"pid":17,"sid":"session-1","msg":"shell.turn.inference_done","ctx":{"loop_index":1,"prompt_tokens":100,"completion_tokens":25,"request_id":"first"}}
{"pid":17,"sid":"session-1","msg":"shell.turn.inference_done","ctx":{"loop_index":1,"prompt_tokens":100,"completion_tokens":25,"request_id":"second"}}
{"pid":17,"sid":"session-1","msg":"shell.turn.inference_done","ctx":{"loop_index":1,"prompt_tokens":100,"completion_tokens":25,"request_id":"first"}}"#,
        );

        let messages = parse_grok_unified_log_file(&path);

        assert_eq!(messages.len(), 2);
        assert_ne!(messages[0].dedup_key, messages[1].dedup_key);
        assert_eq!(messages[0].timestamp, messages[1].timestamp);
        assert_eq!(messages[0].tokens.total(), messages[1].tokens.total());
    }

    #[test]
    fn unified_log_preserves_session_workspace_metadata() {
        let temp = tempfile::TempDir::new().unwrap();
        let logs_dir = temp.path().join("home/.grok/logs");
        let session_dir = temp
            .path()
            .join("home/.grok/sessions/%2Ftmp%2Fproject/session-1");
        std::fs::create_dir_all(&logs_dir).unwrap();
        std::fs::create_dir_all(&session_dir).unwrap();
        std::fs::write(
            session_dir.join("summary.json"),
            r#"{"current_model_id":"grok-4.5","updated_at":"2023-11-14T22:13:20Z"}"#,
        )
        .unwrap();
        let path = logs_dir.join("unified.jsonl");
        std::fs::write(
            &path,
            r#"{"ts":"2023-11-14T22:13:20Z","pid":17,"sid":"session-1","msg":"shell.turn.inference_done","ctx":{"loop_index":1,"prompt_tokens":10,"cached_prompt_tokens":2,"completion_tokens":4,"reasoning_tokens":1}}"#,
        )
        .unwrap();

        let messages = parse_grok_unified_log_file(&path);

        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].model_id, "grok-4.5");
        assert_eq!(messages[0].workspace_key.as_deref(), Some("/tmp/project"));
        assert_eq!(messages[0].workspace_label.as_deref(), Some("project"));
    }

    #[test]
    fn unified_log_applies_pidless_session_model_switch() {
        let (_temp, path) = write_unified_fixture(
            r#"{"ts":"2023-11-14T22:13:18Z","pid":17,"msg":"model catalog: notifying clients","ctx":{"current_model_id":"grok-4.5"}}
{"ts":"2023-11-14T22:13:19Z","pid":17,"sid":"session-with-model-event","msg":"model changed","ctx":{"model":"grok-composer-2.5-fast"}}
{"ts":"2023-11-14T22:13:20Z","pid":17,"sid":"session-with-model-event","msg":"shell.turn.inference_done","ctx":{"loop_index":1,"prompt_tokens":10,"completion_tokens":1}}
{"ts":"2023-11-14T22:13:21Z","sid":"session-with-model-event","msg":"model changed","ctx":{"model":"grok-4.1-fast"}}
{"ts":"2023-11-14T22:13:22Z","pid":17,"sid":"session-with-model-event","msg":"shell.turn.inference_done","ctx":{"loop_index":2,"prompt_tokens":15,"completion_tokens":2}}
{"ts":"2023-11-14T22:13:23Z","pid":17,"sid":"session-without-model-event","msg":"shell.turn.inference_done","ctx":{"loop_index":1,"prompt_tokens":20,"completion_tokens":2}}"#,
        );

        let messages = parse_grok_unified_log_file(&path);

        assert_eq!(messages.len(), 3);
        assert_eq!(messages[0].model_id, "grok-composer-2.5-fast");
        assert_eq!(messages[1].model_id, "grok-4.1-fast");
        assert_eq!(messages[2].model_id, "grok-4.5");
    }

    #[test]
    fn unified_log_expires_pid_scoped_models_on_process_restart() {
        let (_temp, path) = write_unified_fixture(
            r#"{"ts":"2023-11-14T22:13:17Z","sid":"session-stable","msg":"model changed","ctx":{"model":"grok-session"}}
{"ts":"2023-11-14T22:13:18Z","pid":17,"msg":"model catalog: notifying clients","ctx":{"current_model_id":"grok-old"}}
{"ts":"2023-11-14T22:13:19Z","pid":17,"sid":"session-old","msg":"shell.turn.inference_done","ctx":{"loop_index":1,"prompt_tokens":10,"completion_tokens":1}}
{"ts":"2023-11-14T22:13:20Z","pid":17,"msg":"AuthManager::new","src":"shell","ctx":{}}
{"ts":"2023-11-14T22:13:21Z","pid":17,"sid":"session-stable","msg":"shell.turn.inference_done","ctx":{"loop_index":1,"prompt_tokens":15,"completion_tokens":1}}
{"ts":"2023-11-14T22:13:22Z","pid":17,"sid":"session-new","msg":"shell.turn.inference_done","ctx":{"loop_index":1,"prompt_tokens":20,"completion_tokens":2}}
{"ts":"2023-11-14T22:13:23Z","pid":17,"msg":"model catalog: notifying clients","ctx":{"current_model_id":"grok-new"}}
{"ts":"2023-11-14T22:13:24Z","pid":17,"sid":"session-new","msg":"shell.turn.inference_done","ctx":{"loop_index":2,"prompt_tokens":30,"completion_tokens":3}}"#,
        );

        let messages = parse_grok_unified_log_file(&path);

        assert_eq!(messages.len(), 4);
        assert_eq!(messages[0].model_id, "grok-old");
        assert_eq!(messages[1].model_id, "grok-session");
        assert_eq!(messages[2].model_id, UNKNOWN_MODEL);
        assert_eq!(messages[3].model_id, "grok-new");
    }

    #[test]
    fn unified_log_attributes_parent_and_child_models_by_exact_scope() {
        let (_temp, path) = write_unified_fixture(
            r#"{"ts":"2026-07-31T00:00:00Z","pid":17,"msg":"subagent read parent config (live)","ctx":{"session_model_id":" grok-4.6 ","parent_model":"grok-4.5","global_model_id":"grok-4.4"}}
{"ts":"2026-07-31T00:00:01Z","pid":17,"sid":"parent","msg":"shell.turn.inference_done","ctx":{"loop_index":1,"prompt_tokens":10,"completion_tokens":2}}
{"ts":"2026-07-31T00:00:02Z","pid":17,"msg":"subagent spawn credentials","ctx":{"subagent_id":"child-a","effective_model":" grok-4.7 ","effective_model_raw":"raw-a","parent_model":"grok-4.6"}}
{"ts":"2026-07-31T00:00:03Z","pid":17,"sid":"child-a","msg":"shell.turn.inference_done","ctx":{"loop_index":1,"prompt_tokens":11,"completion_tokens":2}}
{"ts":"2026-07-31T00:00:04Z","pid":17,"msg":"subagent spawn credentials","ctx":{"subagent_id":"child-b","effective_model":"grok-4.8","parent_model":"grok-4.6"}}
{"ts":"2026-07-31T00:00:05Z","pid":17,"sid":"child-b","msg":"shell.turn.inference_done","ctx":{"loop_index":1,"prompt_tokens":12,"completion_tokens":2}}
{"ts":"2026-07-31T00:00:06Z","sid":"child-a","msg":"model changed","ctx":{"model":"grok-global"}}
{"ts":"2026-07-31T00:00:07Z","pid":17,"sid":"child-a","msg":"shell.turn.inference_done","ctx":{"loop_index":2,"prompt_tokens":13,"completion_tokens":2}}
{"ts":"2026-07-31T00:00:08Z","sid":"ordinary","msg":"model changed","ctx":{"model":" grok-ordinary "}}
{"ts":"2026-07-31T00:00:09Z","pid":17,"sid":"ordinary","msg":"shell.turn.inference_done","ctx":{"loop_index":1,"prompt_tokens":14,"completion_tokens":2}}"#,
        );

        let messages = parse_grok_unified_log_file(&path);
        assert_eq!(
            messages
                .iter()
                .map(|message| message.model_id.as_str())
                .collect::<Vec<_>>(),
            [
                "grok-4.6",
                "grok-4.7",
                "grok-4.8",
                "grok-4.7",
                "grok-ordinary"
            ]
        );
    }

    #[test]
    fn unified_log_fails_closed_on_conflicting_child_evidence() {
        let (_temp, path) = write_unified_fixture(
            r#"{"ts":"2026-07-31T00:00:00Z","pid":19,"sid":"child","msg":"shell.turn.inference_done","ctx":{"loop_index":1,"prompt_tokens":10,"completion_tokens":2}}
{"ts":"2026-07-31T00:00:01Z","pid":19,"msg":"subagent spawn credentials","ctx":{"subagent_id":"child","effective_model":"grok-4.8"}}
{"ts":"2026-07-31T00:00:02Z","pid":19,"msg":"subagent failed","ctx":{"subagent_id":"child","effective_model":"grok-4.9"}}
{"ts":"2026-07-31T00:00:03Z","pid":19,"sid":"child","msg":"shell.turn.inference_done","ctx":{"loop_index":2,"prompt_tokens":11,"completion_tokens":2}}
{"ts":"2026-07-31T00:00:04Z","pid":19,"msg":"subagent completed","ctx":{"subagent_id":"missing","effective_model":null}}
{"ts":"2026-07-31T00:00:05Z","pid":19,"sid":"missing","msg":"shell.turn.inference_done","ctx":{"loop_index":1,"prompt_tokens":12,"completion_tokens":2}}"#,
        );

        let messages = parse_grok_unified_log_file(&path);
        assert_eq!(messages.len(), 3);
        assert!(messages
            .iter()
            .all(|message| message.model_id == UNKNOWN_MODEL));
    }

    #[test]
    fn unified_log_snapshot_ignores_rows_appended_after_scan_start() {
        use std::io::Write;

        let (_temp, path) = write_unified_fixture(
            r#"{"ts":"2026-07-31T00:00:00Z","pid":23,"sid":"first","msg":"shell.turn.inference_done","ctx":{"loop_index":1,"prompt_tokens":10,"completion_tokens":2}}
"#,
        );
        let prefix_len = std::fs::metadata(&path).unwrap().len();
        std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(
                br#"{"ts":"2026-07-31T00:00:01Z","pid":23,"sid":"second","msg":"shell.turn.inference_done","ctx":{"loop_index":1,"prompt_tokens":11,"completion_tokens":2}}
"#,
            )
            .unwrap();

        assert_eq!(
            parse_grok_unified_log_file_with_prefix(&path, prefix_len).len(),
            1
        );
        assert_eq!(parse_grok_unified_log_file(&path).len(), 2);
    }

    #[test]
    fn selector_recovers_unified_model_and_workspace_from_consistent_legacy_rows() {
        let mut legacy = test_message("covered", "grok:covered:0");
        legacy.model_id = "grok-4.5".to_string().into();
        legacy.set_workspace(
            Some("/tmp/project".to_string()),
            Some("project".to_string()),
        );
        let mut unified = test_message("covered", "grok-unified:covered:1:1:1");
        unified.model_id = UNKNOWN_MODEL.to_string().into();
        unified.workspace_key = None;
        unified.workspace_label = None;

        let messages = prefer_unified_log_messages(vec![legacy, unified]);

        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].model_id, "grok-4.5");
        assert_eq!(messages[0].workspace_key.as_deref(), Some("/tmp/project"));
        assert_eq!(messages[0].workspace_label.as_deref(), Some("project"));
    }

    #[test]
    fn selector_replaces_multi_call_aggregate_with_complete_unified_turn() {
        let mut legacy = test_message("covered", "grok:covered:usage:turn");
        legacy.timestamp = 1_700_000_003_000;
        legacy.tokens = TokenBreakdown {
            input: 300,
            output: 30,
            cache_read: 50,
            reasoning: 10,
            ..Default::default()
        };
        legacy.message_count = 2;
        legacy.cost = 1.25;
        legacy.mark_provider_reported_cost();

        let mut first = test_message("covered", "grok-unified:covered:first");
        first.timestamp = 1_700_000_001_000;
        first.tokens = TokenBreakdown {
            input: 100,
            output: 10,
            cache_read: 20,
            reasoning: 4,
            ..Default::default()
        };
        first.is_turn_start = true;

        let mut second = test_message("covered", "grok-unified:covered:second");
        second.timestamp = 1_700_000_002_000;
        second.tokens = TokenBreakdown {
            input: 200,
            output: 20,
            cache_read: 30,
            reasoning: 6,
            ..Default::default()
        };

        let messages = prefer_unified_log_messages(vec![legacy, first, second]);

        assert_eq!(messages.len(), 2);
        assert!(messages.iter().all(is_unified_log_message));
        assert_eq!(
            messages
                .iter()
                .map(|message| message.message_count)
                .sum::<i32>(),
            2
        );
        let mut total = TokenBreakdown::default();
        for message in &messages {
            add_token_breakdown(&mut total, &message.tokens);
        }
        assert_eq!(total.input, 300);
        assert_eq!(total.output, 30);
        assert_eq!(total.cache_read, 50);
        assert_eq!(total.reasoning, 10);
    }

    #[test]
    fn selector_replaces_single_call_usage_record_written_after_unified_row() {
        // Grok Build writes `turn_completed` after `inference_done`, so the
        // same single-call turn carries a later clock in `updates.jsonl`.
        let tokens = TokenBreakdown {
            input: 24_204,
            output: 525,
            cache_read: 16_256,
            reasoning: 1_252,
            ..Default::default()
        };
        let mut legacy = test_message("covered", "grok:covered:prompt:p1");
        legacy.timestamp = 1_700_000_000_444;
        legacy.tokens = tokens.clone();
        legacy.message_count = 1;
        legacy.cost = 0.117;
        legacy.mark_provider_reported_cost();

        let mut unified = test_message("covered", "grok-unified:covered:e1");
        unified.timestamp = 1_700_000_000_000;
        unified.tokens = tokens;
        unified.is_turn_start = true;

        // An unrelated single-call record with no unified counterpart stays.
        let mut uncovered = test_message("covered", "grok:covered:prompt:p2");
        uncovered.timestamp = 1_700_000_009_000;
        uncovered.tokens.input = 7;
        uncovered.message_count = 1;

        let messages = prefer_unified_log_messages(vec![legacy, unified, uncovered]);

        assert_eq!(messages.len(), 2);
        let unified = messages
            .iter()
            .find(|message| message.dedup_key.as_deref() == Some("grok-unified:covered:e1"))
            .expect("unified row kept");
        // The usage record's reported cost moves to the row that replaces it.
        assert!(unified.has_authoritative_cost());
        assert!((unified.cost - 0.117).abs() < 1e-12);
        assert!(messages
            .iter()
            .any(|message| message.dedup_key.as_deref() == Some("grok:covered:prompt:p2")));
    }

    #[test]
    fn selector_splits_reported_turn_cost_by_unified_estimates() {
        let mut legacy = test_message("covered", "grok:covered:prompt:turn");
        legacy.timestamp = 1_700_000_003_000;
        legacy.tokens = TokenBreakdown {
            input: 300,
            output: 30,
            ..Default::default()
        };
        legacy.message_count = 2;
        legacy.cost = 8.0;
        legacy.mark_provider_reported_cost();

        let mut first = test_message("covered", "grok-unified:covered:first");
        first.timestamp = 1_700_000_001_000;
        first.tokens = TokenBreakdown {
            input: 100,
            output: 10,
            ..Default::default()
        };
        first.is_turn_start = true;
        first.cost = 1.0;
        first.mark_estimated_cost();

        let mut second = test_message("covered", "grok-unified:covered:second");
        second.timestamp = 1_700_000_002_000;
        second.tokens = TokenBreakdown {
            input: 200,
            output: 20,
            ..Default::default()
        };
        second.cost = 3.0;
        second.mark_estimated_cost();

        let messages = prefer_unified_log_messages(vec![legacy, first, second]);

        assert_eq!(messages.len(), 2);
        let cost_of = |key: &str| {
            let message = messages
                .iter()
                .find(|message| message.dedup_key.as_deref() == Some(key))
                .unwrap();
            assert!(message.has_authoritative_cost());
            message.cost
        };
        // 8.0 split 1:3 by the list-price estimates, not 1:2 by tokens.
        assert!((cost_of("grok-unified:covered:first") - 2.0).abs() < 1e-12);
        assert!((cost_of("grok-unified:covered:second") - 6.0).abs() < 1e-12);
    }

    #[test]
    fn selector_splits_reported_cost_by_tokens_when_an_estimate_is_missing() {
        let mut legacy = test_message("covered", "grok:covered:prompt:turn");
        legacy.timestamp = 1_700_000_003_000;
        legacy.tokens.input = 300;
        legacy.message_count = 2;
        legacy.cost = 9.0;
        legacy.mark_provider_reported_cost();

        let mut priced = test_message("covered", "grok-unified:covered:priced");
        priced.timestamp = 1_700_000_001_000;
        priced.tokens.input = 100;
        priced.is_turn_start = true;
        priced.cost = 1.0;
        priced.mark_estimated_cost();

        // No usable price for this call, so its estimate is zero.
        let mut unpriced = test_message("covered", "grok-unified:covered:unpriced");
        unpriced.timestamp = 1_700_000_002_000;
        unpriced.tokens.input = 200;

        let messages = prefer_unified_log_messages(vec![legacy, priced, unpriced]);

        let cost_of = |key: &str| {
            messages
                .iter()
                .find(|message| message.dedup_key.as_deref() == Some(key))
                .unwrap()
                .cost
        };
        assert!((cost_of("grok-unified:covered:priced") - 3.0).abs() < 1e-12);
        assert!((cost_of("grok-unified:covered:unpriced") - 6.0).abs() < 1e-12);
    }

    #[test]
    fn selector_does_not_let_one_unified_row_cover_two_legacy_rows() {
        let tokens = TokenBreakdown {
            input: 500,
            output: 40,
            ..Default::default()
        };
        let mut unified = test_message("covered", "grok-unified:covered:only");
        unified.timestamp = 1_700_000_000_000;
        unified.tokens = tokens.clone();
        unified.is_turn_start = true;

        // Matches the unified turn by tokens.
        let mut by_tokens = test_message("covered", "grok:covered:prompt:a");
        by_tokens.timestamp = 1_700_000_000_200;
        by_tokens.tokens = tokens.clone();
        by_tokens.message_count = 1;

        // Also matches the same unified row by exact timestamp and total.
        let mut by_timestamp = test_message("covered", "grok:covered:usage:b");
        by_timestamp.timestamp = 1_700_000_000_000;
        by_timestamp.tokens = tokens;
        by_timestamp.message_count = 1;

        let messages = prefer_unified_log_messages(vec![by_tokens, by_timestamp, unified]);

        let mut keys = messages
            .iter()
            .map(|message| message.dedup_key.as_deref().unwrap())
            .collect::<Vec<_>>();
        keys.sort_unstable();
        assert_eq!(
            keys,
            vec!["grok-unified:covered:only", "grok:covered:usage:b"]
        );
    }

    #[test]
    fn selector_matches_usage_record_to_nearest_preceding_unified_turn() {
        let tokens = TokenBreakdown {
            input: 800,
            output: 60,
            ..Default::default()
        };
        let unified_at = |key: &str, timestamp: i64| {
            let mut message = test_message("covered", key);
            message.timestamp = timestamp;
            message.tokens = tokens.clone();
            message.is_turn_start = true;
            message
        };
        let usage_at = |key: &str, timestamp: i64, cost: f64| {
            let mut message = test_message("covered", key);
            message.timestamp = timestamp;
            message.tokens = tokens.clone();
            message.message_count = 1;
            message.cost = cost;
            message.mark_provider_reported_cost();
            message
        };

        let messages = prefer_unified_log_messages(vec![
            // Written before any unified turn started: cannot be one of them.
            usage_at("grok:covered:prompt:early", 1_700_000_000_500, 1.0),
            usage_at("grok:covered:prompt:late", 1_700_000_005_100, 2.0),
            unified_at("grok-unified:covered:first", 1_700_000_001_000),
            unified_at("grok-unified:covered:second", 1_700_000_005_000),
        ]);

        let find = |key: &str| {
            messages
                .iter()
                .find(|message| message.dedup_key.as_deref() == Some(key))
        };
        assert!(find("grok:covered:prompt:early").is_some());
        assert!(find("grok:covered:prompt:late").is_none());
        assert!(!find("grok-unified:covered:first")
            .unwrap()
            .has_authoritative_cost());
        let second = find("grok-unified:covered:second").unwrap();
        assert!(second.has_authoritative_cost());
        assert!((second.cost - 2.0).abs() < 1e-12);
    }

    #[test]
    fn selector_retains_uncovered_legacy_history_for_partially_unified_session() {
        let mut older_legacy = test_message("covered", "grok:covered:older");
        older_legacy.timestamp = 1_700_000_000_000;
        older_legacy.tokens.input = 10;

        let mut covered_legacy = test_message("covered", "grok:covered:covered");
        covered_legacy.timestamp = 1_700_000_001_000;
        covered_legacy.tokens.input = 20;

        let mut covered_unified = test_message("covered", "grok-unified:covered:event");
        covered_unified.timestamp = covered_legacy.timestamp;
        covered_unified.tokens.input = covered_legacy.tokens.input;

        let messages =
            prefer_unified_log_messages(vec![older_legacy, covered_legacy, covered_unified]);

        assert_eq!(messages.len(), 2);
        assert!(messages
            .iter()
            .any(|message| message.dedup_key.as_deref() == Some("grok:covered:older")));
        assert!(messages.iter().any(is_unified_log_message));
    }

    #[test]
    fn selector_is_order_invariant_for_activity_and_fallback_rows() {
        let legacy_activity = test_message("covered", "grok:covered:usage:turn");
        let mut legacy_fallback = test_message("covered", "grok:covered:fallback");
        legacy_fallback.tokens.input = 10;
        let unified = test_message("covered", "grok-unified:covered:event");

        let first_order = prefer_unified_log_messages(vec![
            legacy_activity.clone(),
            legacy_fallback.clone(),
            unified.clone(),
        ]);
        let second_order =
            prefer_unified_log_messages(vec![legacy_fallback, legacy_activity, unified]);

        assert_eq!(first_order, second_order);
        assert_eq!(
            first_order
                .iter()
                .map(|message| message.dedup_key.as_deref())
                .collect::<Vec<_>>(),
            vec![Some("grok-unified:covered:event")]
        );
    }

    #[test]
    fn prefers_unified_log_messages_only_for_covered_sessions() {
        let covered_legacy = test_message("covered", "grok:covered:0");
        let uncovered_legacy = test_message("fallback", "grok:fallback:0");
        let covered_unified = test_message("covered", "grok-unified:covered:1:1:1");

        let messages =
            prefer_unified_log_messages(vec![covered_legacy, uncovered_legacy, covered_unified]);

        assert_eq!(messages.len(), 2);
        assert!(messages
            .iter()
            .any(|message| { message.session_id == "covered" && is_unified_log_message(message) }));
        assert!(messages
            .iter()
            .any(|message| message.session_id == "fallback"));
    }

    #[test]
    fn keeps_parsing_updates_after_an_undecodable_line() {
        let mut fixture = Vec::new();
        fixture.extend_from_slice(usage_line("turn-1", 1_700_000_001_000, 10, 1).as_bytes());
        fixture.push(b'\n');
        // A lone 0xff can never appear in valid UTF-8, so `BufRead::lines()`
        // reports this line as `InvalidData`.
        fixture.extend_from_slice(b"{\"garbage\":\"\xff\xfe\"}\n");
        for index in 2..=100i64 {
            fixture.extend_from_slice(
                usage_line(
                    &format!("turn-{index}"),
                    1_700_000_001_000 + index * 1000,
                    10,
                    1,
                )
                .as_bytes(),
            );
            fixture.push(b'\n');
        }

        let (_temp, path) = write_fixture(&fixture, None, None);
        let messages = parse_grok_updates_file(&path);

        assert_eq!(messages.len(), 100);
        assert_eq!(messages.last().unwrap().timestamp, 1_700_000_101_000);
    }

    #[test]
    fn parses_first_update_of_a_bom_prefixed_file() {
        let mut fixture = Vec::new();
        fixture.extend_from_slice("\u{feff}".as_bytes());
        fixture.extend_from_slice(usage_line("turn-1", 1_700_000_001_000, 10, 1).as_bytes());
        fixture.push(b'\n');
        fixture.extend_from_slice(usage_line("turn-2", 1_700_000_002_000, 20, 2).as_bytes());
        fixture.push(b'\n');

        let (_temp, path) = write_fixture(&fixture, None, None);
        let messages = parse_grok_updates_file(&path);

        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0].timestamp, 1_700_000_001_000);
        assert_eq!(messages[0].tokens.input, 10);
    }

    #[test]
    fn keeps_repeated_event_ids_in_distinct_dedup_keys() {
        let (_temp, path) = write_fixture(
            format!(
                "{}\n{}\n",
                usage_line("turn-1", 1_700_000_001_000, 10, 1),
                usage_line("turn-1", 1_700_000_002_000, 20, 2),
            ),
            None,
            None,
        );

        let messages = parse_grok_updates_file(&path);

        assert_eq!(messages.len(), 2);
        assert_ne!(messages[0].dedup_key, messages[1].dedup_key);
        assert_eq!(
            messages[0].dedup_key.as_deref(),
            Some("grok:session-1:usage:0:turn-1")
        );
        assert_eq!(
            messages[1].dedup_key.as_deref(),
            Some("grok:session-1:usage:1:turn-1")
        );
    }

    #[test]
    fn prefers_authoritative_usage_breakdown_when_available() {
        let (_temp, path) = write_fixture(
            r#"{"method":"session/update","params":{"sessionId":"session-1","update":{"sessionUpdate":"user_message_chunk","_meta":{"modelId":"grok-4.5"}},"_meta":{"agentTimestampMs":1700000001000}}}
{"method":"session/update","params":{"sessionId":"session-1","update":{"sessionUpdate":"agent_message_chunk"},"_meta":{"totalTokens":1200,"agentTimestampMs":1700000002000}}}
{"method":"session/update","params":{"sessionId":"session-1","update":{"sessionUpdate":"turn_completed","usage":{"inputTokens":1000,"outputTokens":100,"reasoningTokens":20,"cachedReadTokens":400,"totalTokens":1100,"modelUsage":{"grok-4.5-build":{"inputTokens":1000,"outputTokens":100,"reasoningTokens":20,"cachedReadTokens":400,"totalTokens":1100}}}},"_meta":{"eventId":"turn-1","agentTimestampMs":1700000003000}}}"#,
            None,
            None,
        );

        let messages = parse_grok_updates_file(&path);
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].model_id, "grok-4.5");
        assert_eq!(messages[0].tokens.input, 600);
        assert_eq!(messages[0].tokens.output, 80);
        assert_eq!(messages[0].tokens.cache_read, 400);
        assert_eq!(messages[0].tokens.reasoning, 20);
        assert_eq!(messages[0].timestamp, 1700000003000);
        assert_eq!(
            messages[0].dedup_key.as_deref(),
            Some("grok:session-1:usage:0:turn-1")
        );
    }

    #[test]
    fn parses_inclusive_usage_buckets_without_total_tokens() {
        let (_temp, path) = write_fixture(
            r#"{"method":"session/update","params":{"sessionId":"session-1","update":{"sessionUpdate":"turn_completed","usage":{"inputTokens":100,"outputTokens":25,"reasoningTokens":5,"cachedReadTokens":60}} ,"_meta":{"agentTimestampMs":1700000003000}}}"#,
            None,
            None,
        );

        let messages = parse_grok_updates_file(&path);

        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].tokens.input, 40);
        assert_eq!(messages[0].tokens.output, 20);
        assert_eq!(messages[0].tokens.cache_read, 60);
        assert_eq!(messages[0].tokens.reasoning, 5);
        assert_eq!(messages[0].tokens.total(), 125);
    }

    #[test]
    fn bounds_inclusive_usage_subsets_to_their_reported_totals() {
        let (_temp, path) = write_fixture(
            r#"{"method":"session/update","params":{"sessionId":"session-1","update":{"sessionUpdate":"turn_completed","usage":{"inputTokens":100,"outputTokens":25,"cachedReadTokens":120,"reasoningTokens":30,"totalTokens":125}},"_meta":{"agentTimestampMs":1700000003000}}}"#,
            None,
            None,
        );

        let messages = parse_grok_updates_file(&path);

        assert_eq!(messages.len(), 1);
        let tokens = &messages[0].tokens;
        assert_eq!(tokens.input, 0);
        assert_eq!(tokens.cache_read, 100);
        assert_eq!(tokens.output, 0);
        assert_eq!(tokens.reasoning, 25);
        assert_eq!(tokens.total(), 125);
    }

    #[test]
    fn parses_grok_total_token_deltas_by_turn() {
        let (_temp, path) = write_fixture(
            r#"{"method":"session/update","params":{"sessionId":"session-1","update":{"sessionUpdate":"available_commands_update"},"_meta":{"totalTokens":100,"agentTimestampMs":1700000000000}}}
{"method":"session/update","params":{"sessionId":"session-1","update":{"sessionUpdate":"user_message_chunk","_meta":{"modelId":"grok-composer-2.5-fast"}},"_meta":{"agentTimestampMs":1700000001000}}}
{"method":"session/update","params":{"sessionId":"session-1","update":{"sessionUpdate":"agent_thought_chunk"},"_meta":{"totalTokens":250,"agentTimestampMs":1700000002000}}}
{"method":"session/update","params":{"sessionId":"session-1","update":{"sessionUpdate":"agent_message_chunk"},"_meta":{"totalTokens":300,"agentTimestampMs":1700000003000}}}
{"method":"session/update","params":{"sessionId":"session-1","update":{"sessionUpdate":"user_message_chunk","_meta":{"modelId":"grok-composer-2.5-fast"}},"_meta":{"agentTimestampMs":1700000004000}}}
{"method":"session/update","params":{"sessionId":"session-1","update":{"sessionUpdate":"agent_message_chunk"},"_meta":{"totalTokens":450,"agentTimestampMs":1700000005000}}}"#,
            Some(
                r#"{"current_model_id":"grok-composer-2.5-fast","updated_at":"2023-11-14T22:13:20Z"}"#,
            ),
            None,
        );

        let messages = parse_grok_updates_file(&path);
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0].client, "grok");
        assert_eq!(messages[0].model_id, "grok-composer-2.5-fast");
        assert_eq!(messages[0].provider_id, "xai");
        assert_eq!(messages[0].session_id, "session-1");
        assert_eq!(messages[0].tokens.input, 200);
        assert_eq!(messages[0].tokens.output, 0);
        assert_eq!(messages[0].timestamp, 1700000003000);
        assert_eq!(messages[0].workspace_key.as_deref(), Some("/tmp/project"));
        assert_eq!(messages[0].workspace_label.as_deref(), Some("project"));
        assert_eq!(messages[1].tokens.input, 150);
        assert_eq!(messages[1].timestamp, 1700000005000);
    }

    #[test]
    fn uses_summary_model_when_update_model_is_missing() {
        let (_temp, path) = write_fixture(
            r#"{"method":"session/update","params":{"sessionId":"session-1","update":{"sessionUpdate":"user_message_chunk"},"_meta":{"agentTimestampMs":1700000000000}}}
{"method":"session/update","params":{"sessionId":"session-1","update":{"sessionUpdate":"agent_message_chunk"},"_meta":{"totalTokens":220,"agentTimestampMs":1700000001000}}}"#,
            Some(
                r#"{"current_model_id":"grok-composer-2.5-fast","updated_at":"2023-11-14T22:13:20Z"}"#,
            ),
            None,
        );

        let messages = parse_grok_updates_file(&path);
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].model_id, "grok-composer-2.5-fast");
        assert_eq!(messages[0].tokens.input, 220);
    }

    #[test]
    fn ignores_repeated_and_decreasing_total_tokens() {
        let (_temp, path) = write_fixture(
            r#"{"method":"session/update","params":{"sessionId":"session-1","update":{"sessionUpdate":"available_commands_update"},"_meta":{"totalTokens":100,"agentTimestampMs":1700000000000}}}
{"method":"session/update","params":{"sessionId":"session-1","update":{"sessionUpdate":"user_message_chunk","_meta":{"modelId":"grok-composer-2.5-fast"}},"_meta":{"agentTimestampMs":1700000001000}}}
{"method":"session/update","params":{"sessionId":"session-1","update":{"sessionUpdate":"agent_message_chunk"},"_meta":{"totalTokens":150,"agentTimestampMs":1700000002000}}}
{"method":"session/update","params":{"sessionId":"session-1","update":{"sessionUpdate":"agent_message_chunk"},"_meta":{"totalTokens":150,"agentTimestampMs":1700000003000}}}
{"method":"session/update","params":{"sessionId":"session-1","update":{"sessionUpdate":"agent_message_chunk"},"_meta":{"totalTokens":120,"agentTimestampMs":1700000004000}}}
{"method":"session/update","params":{"sessionId":"session-1","update":{"sessionUpdate":"agent_message_chunk"},"_meta":{"totalTokens":200,"agentTimestampMs":1700000005000}}}"#,
            None,
            None,
        );

        let messages = parse_grok_updates_file(&path);
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].tokens.input, 100);
        assert_eq!(messages[0].timestamp, 1700000005000);
    }

    #[test]
    fn preserves_total_tokens_without_model_metadata() {
        let (_temp, path) = write_fixture(
            r#"{"method":"session/update","params":{"sessionId":"session-1","update":{"sessionUpdate":"available_commands_update"},"_meta":{"totalTokens":120,"agentTimestampMs":1700000000000}}}"#,
            None,
            None,
        );

        let messages = parse_grok_updates_file(&path);
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].model_id, UNKNOWN_MODEL);
        assert_eq!(messages[0].tokens.input, 120);
        assert_eq!(messages[0].timestamp, 1700000000000);
    }

    #[test]
    fn creates_unknown_model_turn_without_model_metadata() {
        let (_temp, path) = write_fixture(
            r#"{"method":"session/update","params":{"sessionId":"session-1","update":{"sessionUpdate":"available_commands_update"},"_meta":{"totalTokens":100,"agentTimestampMs":1700000000000}}}
{"method":"session/update","params":{"sessionId":"session-1","update":{"sessionUpdate":"agent_message_chunk"},"_meta":{"totalTokens":250,"agentTimestampMs":1700000002000}}}"#,
            None,
            None,
        );

        let messages = parse_grok_updates_file(&path);
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].model_id, UNKNOWN_MODEL);
        assert_eq!(messages[0].tokens.input, 150);
        assert_eq!(messages[0].timestamp, 1700000002000);
    }

    #[test]
    fn adds_signals_reconciliation_when_compaction_exceeds_updates() {
        let (_temp, path) = write_fixture(
            r#"{"method":"session/update","params":{"sessionId":"session-1","update":{"sessionUpdate":"user_message_chunk","_meta":{"modelId":"grok-build"}},"_meta":{"agentTimestampMs":1700000000000}}}
{"method":"session/update","params":{"sessionId":"session-1","update":{"sessionUpdate":"agent_message_chunk"},"_meta":{"totalTokens":171056,"agentTimestampMs":1700000001000}}}"#,
            None,
            Some(
                r#"{"primaryModelId":"grok-build","totalTokensBeforeCompaction":3224659,"contextTokensUsed":172309}"#,
            ),
        );

        let messages = parse_grok_updates_file(&path);
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0].tokens.input, 171056);
        assert_eq!(messages[1].tokens.input, 3225912);
        assert_eq!(messages[1].model_id, "grok-build");
        assert_eq!(
            messages[1].dedup_key.as_deref(),
            Some("grok:session-1:signals")
        );
        assert_eq!(
            messages
                .iter()
                .map(|message| message.tokens.input)
                .sum::<i64>(),
            3396968
        );
    }

    #[test]
    fn signals_reconciliation_anchors_timestamp_to_last_update_not_file_mtime() {
        // The signals.json is written "now" (mtime far in the future relative to
        // the update timestamps). The reconciliation delta must be dated by the
        // last recorded update (1700000001000), NOT the signals.json mtime, so a
        // live session's extra does not migrate to a new day on every rescan.
        let (_temp, path) = write_fixture(
            r#"{"method":"session/update","params":{"sessionId":"session-1","update":{"sessionUpdate":"user_message_chunk","_meta":{"modelId":"grok-build"}},"_meta":{"agentTimestampMs":1700000000000}}}
{"method":"session/update","params":{"sessionId":"session-1","update":{"sessionUpdate":"agent_message_chunk"},"_meta":{"totalTokens":171056,"agentTimestampMs":1700000001000}}}"#,
            None,
            Some(
                r#"{"primaryModelId":"grok-build","totalTokensBeforeCompaction":3224659,"contextTokensUsed":172309}"#,
            ),
        );

        let messages = parse_grok_updates_file(&path);
        assert_eq!(messages.len(), 2);
        assert_eq!(
            messages[1].dedup_key.as_deref(),
            Some("grok:session-1:signals")
        );
        assert_eq!(messages[1].timestamp, 1700000001000);
    }

    #[test]
    fn skips_signals_reconciliation_when_updates_already_cover_signals() {
        let (_temp, path) = write_fixture(
            r#"{"method":"session/update","params":{"sessionId":"session-1","update":{"sessionUpdate":"user_message_chunk"},"_meta":{"agentTimestampMs":1700000000000}}}
{"method":"session/update","params":{"sessionId":"session-1","update":{"sessionUpdate":"agent_message_chunk"},"_meta":{"totalTokens":500,"agentTimestampMs":1700000001000}}}"#,
            None,
            Some(r#"{"primaryModelId":"grok-build","contextTokensUsed":400}"#),
        );

        let messages = parse_grok_updates_file(&path);
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].tokens.input, 500);
    }

    #[test]
    fn uses_signals_model_when_updates_model_is_missing() {
        let (_temp, path) = write_fixture(
            r#"{"method":"session/update","params":{"sessionId":"session-1","update":{"sessionUpdate":"available_commands_update"},"_meta":{"totalTokens":50,"agentTimestampMs":1700000000000}}}"#,
            None,
            Some(r#"{"primaryModelId":"grok-composer-2.5-fast","contextTokensUsed":250}"#),
        );

        let messages = parse_grok_updates_file(&path);
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0].tokens.input, 50);
        assert_eq!(messages[1].tokens.input, 200);
        assert_eq!(messages[1].model_id, "grok-composer-2.5-fast");
    }

    #[test]
    fn ignores_non_terminal_usage_snapshots() {
        let (_temp, path) = write_fixture(
            r#"{"method":"session/update","params":{"sessionId":"probe-session","update":{"sessionUpdate":"response_completed","usage":{"inputTokens":100,"outputTokens":20,"modelCalls":1,"costUsdTicks":10000000000}},"_meta":{"eventId":"response-1","agentTimestampMs":1790900000000}}}
{"method":"session/update","params":{"sessionId":"probe-session","update":{"sessionUpdate":"turn_completed","usage":{"inputTokens":100,"outputTokens":20,"modelCalls":1,"costUsdTicks":10000000000}},"_meta":{"eventId":"turn-1","agentTimestampMs":1790900001000}}}"#,
            None,
            None,
        );

        let messages = parse_grok_updates_file(&path);
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].tokens.total(), 120);
        assert!((messages[0].cost - 1.0).abs() < 1e-9);
    }

    #[test]
    fn prompt_id_retransmission_keeps_one_complete_usage_row() {
        let (_temp, path) = write_fixture(
            r#"{"method":"session/update","params":{"sessionId":"probe-session","update":{"sessionUpdate":"turn_completed","prompt_id":"prompt-1","usage":{"inputTokens":100,"outputTokens":20,"modelCalls":1}},"_meta":{"eventId":"shared","agentTimestampMs":1790900000000}}}
{"method":"session/update","params":{"sessionId":"probe-session","update":{"sessionUpdate":"turn_completed","prompt_id":"prompt-1","usage":{"inputTokens":120,"outputTokens":30,"modelCalls":1,"costUsdTicks":10000000000}},"_meta":{"eventId":"shared","agentTimestampMs":1790900001000}}}"#,
            None,
            None,
        );

        let messages = parse_grok_updates_file(&path);
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].tokens.total(), 150);
        assert!((messages[0].cost - 1.0).abs() < 1e-9);
        assert_eq!(
            messages[0].dedup_key.as_deref(),
            Some("grok:session-1:prompt:prompt-1")
        );
    }

    #[test]
    fn reused_event_id_with_distinct_prompt_ids_keeps_both_turns() {
        let (_temp, path) = write_fixture(
            r#"{"method":"session/update","params":{"sessionId":"probe-session","update":{"sessionUpdate":"turn_completed","promptId":"prompt-1","usage":{"inputTokens":100,"outputTokens":20,"modelCalls":1}},"_meta":{"eventId":"shared","agentTimestampMs":1790900000000}}}
{"method":"session/update","params":{"sessionId":"probe-session","update":{"sessionUpdate":"turn_completed","promptId":"prompt-2","usage":{"inputTokens":120,"outputTokens":30,"modelCalls":1}},"_meta":{"eventId":"shared","agentTimestampMs":1790900001000}}}"#,
            None,
            None,
        );

        let messages = parse_grok_updates_file(&path);
        assert_eq!(messages.len(), 2);
        assert_ne!(messages[0].dedup_key, messages[1].dedup_key);
    }

    #[test]
    fn parses_turn_completed_model_calls_and_cost_usd_ticks() {
        let (_temp, path) = write_fixture(
            r#"{"method":"session/update","params":{"sessionId":"probe-session","update":{"sessionUpdate":"user_message_chunk"},"_meta":{"agentTimestampMs":1790900000000}}}
{"method":"session/update","params":{"sessionId":"probe-session","update":{"sessionUpdate":"turn_completed","usage":{"inputTokens":372794,"outputTokens":8021,"totalTokens":380815,"cachedReadTokens":314112,"reasoningTokens":4144,"modelCalls":8,"costUsdTicks":12345000000,"modelUsage":{"grok-4.5":{"inputTokens":372794,"outputTokens":8021,"totalTokens":380815,"cachedReadTokens":314112,"reasoningTokens":4144,"modelCalls":8}}}},"_meta":{"eventId":"turn-1","agentTimestampMs":1790900001000}}}"#,
            None,
            None,
        );

        let messages = parse_grok_updates_file(&path);
        assert_eq!(messages.len(), 1);
        let msg = &messages[0];
        assert_eq!(msg.model_id, "grok-4.5");
        assert_eq!(msg.message_count, 8);
        assert_eq!(msg.cost_source, CostSource::ProviderReported);
        assert!((msg.cost - 1.2345).abs() < 1e-9);
        assert_eq!(msg.tokens.input, 58_682);
        assert_eq!(msg.tokens.cache_read, 314_112);
        assert_eq!(msg.tokens.output, 3_877);
        assert_eq!(msg.tokens.reasoning, 4_144);
    }

    #[test]
    fn parses_model_calls_and_cost_ticks_from_model_usage_when_top_level_absent() {
        let (_temp, path) = write_fixture(
            r#"{"method":"session/update","params":{"sessionId":"probe-session","update":{"sessionUpdate":"turn_completed","usage":{"inputTokens":100,"outputTokens":20,"modelUsage":{"grok-4.5":{"inputTokens":100,"outputTokens":20,"modelCalls":5,"costUsdTicks":10000000000}}}},"_meta":{"eventId":"turn-1","agentTimestampMs":1790900001000}}}"#,
            None,
            None,
        );

        let messages = parse_grok_updates_file(&path);
        assert_eq!(messages.len(), 1);
        let msg = &messages[0];
        assert_eq!(msg.message_count, 5);
        assert_eq!(msg.cost_source, CostSource::ProviderReported);
        assert!((msg.cost - 1.0).abs() < 1e-9);
    }

    #[test]
    fn rejects_partial_or_incomplete_reported_costs() {
        let (_temp, path) = write_fixture(
            r#"{"method":"session/update","params":{"sessionId":"probe-session","update":{"sessionUpdate":"turn_completed","usage":{"inputTokens":100,"outputTokens":20,"modelCalls":1,"costUsdTicks":10000000000,"costIsPartial":true}}},"_meta":{"eventId":"turn-partial","agentTimestampMs":1790900001000}}
{"method":"session/update","params":{"sessionId":"probe-session","update":{"sessionUpdate":"turn_completed","usage":{"inputTokens":200,"outputTokens":30,"modelCalls":1,"costUsdTicks":20000000000,"usageIsIncomplete":true}}},"_meta":{"eventId":"turn-incomplete","agentTimestampMs":1790900002000}}"#,
            None,
            None,
        );

        let messages = parse_grok_updates_file(&path);
        assert_eq!(messages.len(), 2);
        for message in messages {
            assert_eq!(message.cost, 0.0);
            assert_eq!(message.cost_source, CostSource::Unknown);
        }
    }

    #[test]
    fn rejects_partial_per_model_cost_sum() {
        let (_temp, path) = write_fixture(
            r#"{"method":"session/update","params":{"sessionId":"probe-session","update":{"sessionUpdate":"turn_completed","usage":{"inputTokens":300,"outputTokens":30,"modelUsage":{"grok-4.5":{"inputTokens":100,"outputTokens":10,"modelCalls":1,"costUsdTicks":10000000000},"grok-4.6":{"inputTokens":200,"outputTokens":20,"modelCalls":1}}}}},"_meta":{"eventId":"turn-1","agentTimestampMs":1790900001000}}"#,
            None,
            None,
        );

        let messages = parse_grok_updates_file(&path);
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].message_count, 2);
        assert_eq!(messages[0].cost, 0.0);
        assert_eq!(messages[0].cost_source, CostSource::Unknown);
    }

    #[test]
    fn does_not_use_partial_per_model_call_count() {
        let (_temp, path) = write_fixture(
            r#"{"method":"session/update","params":{"sessionId":"probe-session","update":{"sessionUpdate":"turn_completed","usage":{"inputTokens":300,"outputTokens":30,"modelUsage":{"grok-4.5":{"inputTokens":100,"outputTokens":10,"modelCalls":2},"grok-4.6":{"inputTokens":200,"outputTokens":20}}}}},"_meta":{"eventId":"turn-1","agentTimestampMs":1790900001000}}"#,
            None,
            None,
        );

        let messages = parse_grok_updates_file(&path);
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].message_count, 1);
    }

    #[test]
    fn cost_only_completion_does_not_replace_token_fallback() {
        let (_temp, path) = write_fixture(
            r#"{"method":"session/update","params":{"sessionId":"probe-session","update":{"sessionUpdate":"user_message_chunk"},"_meta":{"totalTokens":0,"agentTimestampMs":1790900000000}}}
{"method":"session/update","params":{"sessionId":"probe-session","update":{"sessionUpdate":"agent_message_chunk"},"_meta":{"totalTokens":100,"agentTimestampMs":1790900001000}}}
{"method":"session/update","params":{"sessionId":"probe-session","update":{"sessionUpdate":"turn_completed","usage":{"costUsdTicks":10000000000,"modelCalls":1}},"_meta":{"eventId":"turn-1","agentTimestampMs":1790900002000}}}"#,
            None,
            None,
        );

        let messages = parse_grok_updates_file(&path);
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].tokens.total(), 100);
        assert_eq!(messages[0].cost, 0.0);
        assert_eq!(messages[0].cost_source, CostSource::Unknown);
    }

    #[test]
    fn parses_reproduction_turn_completed_without_cost_ticks() {
        let (_temp, path) = write_fixture(
            r#"{"method":"session/update","params":{"sessionId":"probe-session","update":{"sessionUpdate":"user_message_chunk"},"_meta":{"agentTimestampMs":1790900000000}}}
{"method":"session/update","params":{"sessionId":"probe-session","update":{"sessionUpdate":"turn_completed","usage":{"inputTokens":372794,"outputTokens":8021,"totalTokens":380815,"cachedReadTokens":314112,"reasoningTokens":4144,"modelCalls":8,"modelUsage":{"grok-4.5":{"inputTokens":372794,"outputTokens":8021,"totalTokens":380815,"cachedReadTokens":314112,"reasoningTokens":4144,"modelCalls":8}}}},"_meta":{"eventId":"turn-1","agentTimestampMs":1790900001000}}}"#,
            None,
            None,
        );

        let messages = parse_grok_updates_file(&path);
        assert_eq!(messages.len(), 1);
        let msg = &messages[0];
        assert_eq!(msg.model_id, "grok-4.5");
        assert_eq!(msg.message_count, 8);
        assert_eq!(msg.cost_source, CostSource::Unknown);
        assert_eq!(msg.tokens.input, 58_682);
        assert_eq!(msg.tokens.cache_read, 314_112);
        assert_eq!(msg.tokens.output, 3_877);
        assert_eq!(msg.tokens.reasoning, 4_144);
    }

    fn write_agent_host_fixture(
        session_id: &str,
        usage_json: &str,
        meta_json: Option<&str>,
        session_model: Option<&str>,
    ) -> (tempfile::TempDir, PathBuf) {
        let temp = tempfile::TempDir::new().unwrap();
        let session_dir = temp
            .path()
            .join(".grok")
            .join("agent-host")
            .join("sessions")
            .join(session_id);
        std::fs::create_dir_all(&session_dir).unwrap();
        let usage_path = session_dir.join("usage.json");
        std::fs::write(&usage_path, usage_json).unwrap();
        if let Some(meta_json) = meta_json {
            std::fs::write(session_dir.join("meta.json"), meta_json).unwrap();
        }
        if let Some(session_model) = session_model {
            std::fs::write(session_dir.join("grok-session-model"), session_model).unwrap();
        }
        (temp, usage_path)
    }

    #[test]
    fn parses_agent_host_usage_file_turns_with_inclusive_buckets_and_meta() {
        let (_temp, path) = write_agent_host_fixture(
            "128d6723-a0d4-45cf-9a43-a9c2585ed99e",
            r#"{"sessionId":"128d6723-a0d4-45cf-9a43-a9c2585ed99e","updatedAt":"2026-12-04T13:32:20.026805202+00:00","session":{"inputTokens":356014,"outputTokens":4072,"cachedReadTokens":290304,"cacheCreationTokens":0,"reasoningTokens":2729,"totalTokens":360086,"modelCalls":7,"turnCount":2,"primaryModelId":"grok-4.7","modelUsage":{"grok-4.7":{"inputTokens":356014,"outputTokens":4072,"cachedReadTokens":290304,"cacheCreationTokens":0,"reasoningTokens":2729,"totalTokens":360086,"modelCalls":7}}},"turns":[{"turnNumber":1,"endedAt":"2026-12-04T13:28:36.219163088+00:00","turnId":"b38eaf47-2f79-4868-a2ea-6b7017ee419e","inputTokens":288253,"outputTokens":3665,"cachedReadTokens":223744,"cacheCreationTokens":0,"reasoningTokens":2457,"totalTokens":291918,"modelCalls":6,"turnCount":1,"primaryModelId":"grok-4.7","modelUsage":{"grok-4.7":{"inputTokens":288253,"outputTokens":3665,"cachedReadTokens":223744,"cacheCreationTokens":0,"reasoningTokens":2457,"totalTokens":291918,"modelCalls":6}}},{"turnNumber":2,"endedAt":"2026-12-04T13:30:42.297479410+00:00","turnId":"ce4ab5b4-e25f-4681-961d-1ec68bce7925","inputTokens":67761,"outputTokens":407,"cachedReadTokens":66560,"cacheCreationTokens":0,"reasoningTokens":272,"totalTokens":68168,"modelCalls":1,"turnCount":1,"primaryModelId":"grok-4.7","modelUsage":{"grok-4.7":{"inputTokens":67761,"outputTokens":407,"cachedReadTokens":66560,"cacheCreationTokens":0,"reasoningTokens":272,"totalTokens":68168,"modelCalls":1}}}]}"#,
            Some(
                r#"{"schemaVersion":1,"sessionId":"128d6723-a0d4-45cf-9a43-a9c2585ed99e","createdAtMs":1796390859741,"updatedAtMs":1796391140169,"workspacePaths":["/tmp/example-project"]}"#,
            ),
            Some("grok-4.7\n"),
        );

        let messages = parse_grok_file(&path);
        assert_eq!(messages.len(), 2);

        let first = &messages[0];
        assert_eq!(first.model_id, "grok-4.7");
        assert_eq!(first.session_id, "128d6723-a0d4-45cf-9a43-a9c2585ed99e");
        assert_eq!(first.message_count, 6);
        assert_eq!(
            first.tokens,
            TokenBreakdown {
                input: 64_509,
                output: 1_208,
                cache_read: 223_744,
                reasoning: 2_457,
                ..Default::default()
            }
        );
        assert_eq!(first.workspace_key.as_deref(), Some("/tmp/example-project"));
        assert_eq!(first.workspace_label.as_deref(), Some("example-project"));

        let second = &messages[1];
        assert_eq!(second.message_count, 1);
        assert_eq!(
            second.tokens,
            TokenBreakdown {
                input: 1_201,
                output: 135,
                cache_read: 66_560,
                reasoning: 272,
                ..Default::default()
            }
        );
        assert!(second.timestamp > first.timestamp);
    }

    #[test]
    fn parses_agent_host_usage_multi_model_turn_and_cost_ticks() {
        let (_temp, path) = write_agent_host_fixture(
            "multi-model-session",
            r#"{"sessionId":"multi-model-session","updatedAt":"2026-12-04T15:00:00Z","session":{"inputTokens":300,"outputTokens":40,"cachedReadTokens":100,"reasoningTokens":10,"totalTokens":340,"modelCalls":3,"primaryModelId":"grok-4.7"},"turns":[{"turnNumber":1,"endedAt":"2026-12-04T14:59:00Z","turnId":"turn-multi","inputTokens":300,"outputTokens":40,"cachedReadTokens":100,"reasoningTokens":10,"totalTokens":340,"modelCalls":3,"primaryModelId":"grok-4.7","modelUsage":{"grok-4.7":{"inputTokens":200,"outputTokens":30,"cachedReadTokens":80,"reasoningTokens":8,"totalTokens":230,"modelCalls":2,"costUsdTicks":5000000000},"grok-4.5":{"inputTokens":100,"outputTokens":10,"cachedReadTokens":20,"reasoningTokens":2,"totalTokens":110,"modelCalls":1,"costUsdTicks":2500000000}}}]}"#,
            None,
            None,
        );

        let messages = parse_grok_file(&path);
        assert_eq!(messages.len(), 2);
        // Only the first model row of a multi-model turn marks turn start.
        assert_eq!(messages.iter().filter(|m| m.is_turn_start).count(), 1);

        let m45 = messages.iter().find(|m| m.model_id == "grok-4.5").unwrap();
        assert_eq!(m45.message_count, 1);
        assert_eq!(
            m45.tokens,
            TokenBreakdown {
                input: 80,
                output: 8,
                cache_read: 20,
                reasoning: 2,
                ..Default::default()
            }
        );
        assert_eq!(m45.cost_source, CostSource::ProviderReported);
        assert!((m45.cost - 0.25).abs() < 1e-9);

        let m47 = messages.iter().find(|m| m.model_id == "grok-4.7").unwrap();
        assert_eq!(m47.message_count, 2);
        assert_eq!(
            m47.tokens,
            TokenBreakdown {
                input: 120,
                output: 22,
                cache_read: 80,
                reasoning: 8,
                ..Default::default()
            }
        );
        assert_eq!(m47.cost_source, CostSource::ProviderReported);
        assert!((m47.cost - 0.5).abs() < 1e-9);

        // Explicit JSON null falls through to fallback keys, a started-only turn uses
        // startedAt, a duplicate turnNumber stays a separate turn, and a single modelUsage
        // entry omitting modelCalls inherits the turn's modelCalls.
        let (_temp_edge, edge_path) = write_agent_host_fixture(
            "edge-cases",
            r#"{"sessionId":"edge-cases","updatedAt":null,"session":{"updatedAt":"2026-12-04T16:00:00Z","inputTokens":600,"outputTokens":70,"cachedReadTokens":100,"reasoningTokens":10,"totalTokens":670,"modelCalls":10},"turns":[{"turnNumber":1,"endedAt":null,"startedAt":"2026-12-04T15:00:00Z","inputTokens":300,"outputTokens":40,"cachedReadTokens":100,"reasoningTokens":10,"totalTokens":340,"modelCalls":3,"costUsdTicks":7500000000,"modelUsage":{"grok-4.7":{"inputTokens":200,"outputTokens":30,"cachedReadTokens":80,"reasoningTokens":8,"totalTokens":230,"modelCalls":2},"grok-4.5":{"inputTokens":100,"outputTokens":10,"cachedReadTokens":20,"reasoningTokens":2,"totalTokens":110,"modelCalls":1}}},{"turnNumber":2,"endedAt":"2026-12-04T15:05:00Z","primaryModelId":null,"modelId":"grok-4.7","inputTokens":100,"outputTokens":10,"totalTokens":110,"modelCalls":6,"costUsdTicks":9000000000,"modelUsage":{"grok-4.7":{"inputTokens":100,"outputTokens":10,"totalTokens":110,"costIsPartial":true}}},{"turnNumber":2,"endedAt":"2026-12-04T15:10:00Z","primaryModelId":"grok-4.7","inputTokens":200,"outputTokens":20,"cachedReadTokens":0,"reasoningTokens":0,"totalTokens":220,"modelCalls":1,"modelUsage":{"grok-4.7":{"inputTokens":200,"outputTokens":20,"totalTokens":220}}}]}"#,
            Some(
                r#"{"updatedAtMs":null,"createdAtMs":1796390859741,"workspacePath":null,"workspace":"/tmp/null-fallback"}"#,
            ),
            None,
        );
        let edge_msgs = parse_grok_file(&edge_path);
        assert_eq!(edge_msgs.len(), 4);
        assert_eq!(
            edge_msgs[0].workspace_key.as_deref(),
            Some("/tmp/null-fallback")
        );
        // Turn 1 uses startedAt (not updatedAt).
        assert_eq!(edge_msgs[0].timestamp, 1_796_396_400_000);
        // Two completed turns share turnNumber=2 and still get distinct dedup keys; the first
        // one inherits the turn's modelCalls=6.
        assert_ne!(edge_msgs[2].dedup_key, edge_msgs[3].dedup_key);
        assert_eq!(edge_msgs[2].model_id, "grok-4.7");
        assert_eq!(edge_msgs[2].message_count, 6);
    }

    #[test]
    fn parses_agent_host_usage_session_fallback_and_gap_reconciliation() {
        let (_temp_empty, empty_turns_path) = write_agent_host_fixture(
            "session-only",
            r#"{"sessionId":"session-only","updatedAt":"2026-12-04T15:00:00Z","session":{"inputTokens":1000,"outputTokens":100,"cachedReadTokens":600,"reasoningTokens":40,"totalTokens":1100,"modelCalls":4},"turns":[]}"#,
            None,
            Some("grok-4.7\n"),
        );

        let messages = parse_grok_file(&empty_turns_path);
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].model_id, "grok-4.7");
        assert_eq!(messages[0].message_count, 4);
        assert_eq!(
            messages[0].tokens,
            TokenBreakdown {
                input: 400,
                output: 60,
                cache_read: 600,
                reasoning: 40,
                ..Default::default()
            }
        );

        // When explicit updatedAt is present, session-gap anchors to updatedAt (so trailing
        // turns recorded after the last turn entry retain their completion clock for dedup).
        let (_temp_gap, gap_path) = write_agent_host_fixture(
            "session-with-gap",
            r#"{"sessionId":"session-with-gap","updatedAt":"2026-12-05T00:00:00Z","session":{"inputTokens":1000,"outputTokens":100,"cachedReadTokens":500,"reasoningTokens":20,"totalTokens":1100,"modelCalls":3,"primaryModelId":"grok-4.7"},"turns":[{"turnNumber":1,"endedAt":"2026-12-04T12:00:00Z","turnId":"t1","inputTokens":400,"outputTokens":40,"cachedReadTokens":200,"reasoningTokens":10,"totalTokens":440,"modelCalls":1,"primaryModelId":"grok-4.7"}]}"#,
            None,
            None,
        );

        let gap_messages = parse_grok_file(&gap_path);
        assert_eq!(gap_messages.len(), 2);
        assert_eq!(gap_messages[0].tokens.total(), 440);
        assert_eq!(
            gap_messages[1].tokens,
            TokenBreakdown {
                input: 300,
                output: 50,
                cache_read: 300,
                reasoning: 10,
                ..Default::default()
            }
        );
        assert_eq!(gap_messages[1].message_count, 2);
        assert!(gap_messages[1].timestamp > gap_messages[0].timestamp);

        // When explicit updatedAt is absent, session-gap anchors to the latest turn
        // rather than drifting to file mtime.
        let (_temp_gap_no_ts, gap_no_ts_path) = write_agent_host_fixture(
            "session-gap-no-updated-at",
            r#"{"sessionId":"session-gap-no-updated-at","session":{"inputTokens":1000,"outputTokens":100,"cachedReadTokens":500,"reasoningTokens":20,"totalTokens":1100,"modelCalls":3,"primaryModelId":"grok-4.7"},"turns":[{"turnNumber":1,"endedAt":"2026-12-04T12:00:00Z","turnId":"t1","inputTokens":400,"outputTokens":40,"cachedReadTokens":200,"reasoningTokens":10,"totalTokens":440,"modelCalls":1,"primaryModelId":"grok-4.7"}]}"#,
            None,
            None,
        );
        let gap_no_ts_messages = parse_grok_file(&gap_no_ts_path);
        assert_eq!(gap_no_ts_messages.len(), 2);
        assert_eq!(
            gap_no_ts_messages[1].timestamp,
            gap_no_ts_messages[0].timestamp
        );
    }

    #[test]
    fn parse_grok_file_ignores_unrelated_usage_json() {
        let (_temp, path) = write_agent_host_fixture("unrelated", r#"{"foo":"bar"}"#, None, None);
        assert!(parse_grok_file(&path).is_empty());
    }

    #[test]
    fn parse_grok_agent_host_usage_skips_legacy_companion_beside_updates_jsonl() {
        let usage_json = r#"{"sessionId":"legacy-sess","updatedAt":"2026-09-10T12:05:00Z","session":{"inputTokens":300,"outputTokens":30,"cachedReadTokens":60,"reasoningTokens":6,"totalTokens":330,"modelCalls":3,"primaryModelId":"grok-4.6-build"},"turns":[{"turnNumber":2,"endedAt":"2026-09-10T12:05:00Z","inputTokens":300,"outputTokens":30,"cachedReadTokens":60,"reasoningTokens":6,"totalTokens":330,"modelCalls":3,"turnCount":1,"primaryModelId":"grok-4.6-build"}]}"#;
        let (_temp_legacy, updates_path) = write_legacy_fixture_for_session(
            "legacy-sess",
            r#"{"method":"session/update","params":{"sessionId":"legacy-sess","update":{"sessionUpdate":"turn_completed","promptId":"p1","usage":{"inputTokens":300,"outputTokens":30,"cachedReadTokens":60,"reasoningTokens":6,"totalTokens":330,"modelCalls":3}},"_meta":{"agentTimestampMs":1789041900000,"modelId":"grok-4.6"}}}"#,
        );
        let companion_usage_path = updates_path.parent().unwrap().join("usage.json");
        std::fs::write(&companion_usage_path, usage_json).unwrap();

        assert!(parse_grok_agent_host_usage_file(&companion_usage_path).is_empty());
        assert!(parse_grok_file(&companion_usage_path).is_empty());

        let legacy_msgs = parse_grok_file(&updates_path);
        assert_eq!(legacy_msgs.len(), 1);
        assert_eq!(legacy_msgs[0].model_id, "grok-4.6");

        // Standalone / agent-host `usage.json` without a sibling `updates.jsonl`
        // still parses normally, including when a sibling directory (not a file)
        // happens to be named `updates.jsonl`.
        let standalone = tempfile::TempDir::new().unwrap();
        let standalone_usage = standalone.path().join("usage.json");
        std::fs::write(&standalone_usage, usage_json).unwrap();
        let parsed = parse_grok_file(&standalone_usage);
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].tokens.total(), 330);

        std::fs::create_dir(standalone.path().join("updates.jsonl")).unwrap();
        let parsed_with_dir = parse_grok_file(&standalone_usage);
        assert_eq!(parsed_with_dir.len(), 1);
        assert_eq!(parsed_with_dir[0].tokens.total(), 330);
        assert_eq!(parse_grok_agent_host_usage_file(&standalone_usage).len(), 1);
    }

    #[test]
    fn prefer_unified_log_messages_deduplicates_multi_model_and_single_call_turns() {
        // Multi-model turn where grok-4.7 has partial reported cost ($0.50) and grok-4.5
        // omits cost, plus a second single-call turn.
        let (_temp_ah, usage_path) = write_agent_host_fixture(
            "session-1",
            r#"{"sessionId":"session-1","updatedAt":"2026-12-04T13:30:00Z","session":{"inputTokens":400,"outputTokens":50,"cachedReadTokens":100,"reasoningTokens":10,"totalTokens":450,"modelCalls":4,"primaryModelId":"grok-4.7"},"turns":[{"turnNumber":1,"endedAt":"2026-12-04T13:28:36Z","turnId":"t-multi","inputTokens":300,"outputTokens":40,"cachedReadTokens":100,"reasoningTokens":10,"totalTokens":340,"modelCalls":3,"primaryModelId":"grok-4.7","modelUsage":{"grok-4.7":{"inputTokens":200,"outputTokens":30,"cachedReadTokens":80,"reasoningTokens":8,"totalTokens":230,"modelCalls":2,"costUsdTicks":5000000000},"grok-4.5":{"inputTokens":100,"outputTokens":10,"cachedReadTokens":20,"reasoningTokens":2,"totalTokens":110,"modelCalls":1}}},{"turnNumber":2,"endedAt":"2026-12-04T13:30:00Z","turnId":"t-single","inputTokens":100,"outputTokens":10,"cachedReadTokens":0,"reasoningTokens":0,"totalTokens":110,"modelCalls":1,"primaryModelId":"grok-4.7"}]}"#,
            None,
            None,
        );
        // Legacy updates recorded at differing timestamps (+2s / +1.5s):
        // (1) aggregate duplicate of the multi-model turn carrying full $0.75 reported cost,
        // (2) duplicate of the single-call turn, and (3) a distinct single-call turn at the
        // same timestamp and total (110) with a different breakdown/model.
        let (_temp_legacy, updates_path) = write_fixture(
            concat!(
                r#"{"method":"session/update","params":{"sessionId":"session-1","update":{"sessionUpdate":"turn_completed","promptId":"dup-multi","usage":{"inputTokens":300,"outputTokens":40,"cachedReadTokens":100,"reasoningTokens":10,"totalTokens":340,"modelCalls":3,"costUsdTicks":7500000000}},"_meta":{"agentTimestampMs":1796390918000,"modelId":"grok-4.7"}}}"#,
                "\n",
                r#"{"method":"session/update","params":{"sessionId":"session-1","update":{"sessionUpdate":"turn_completed","promptId":"dup-single","usage":{"inputTokens":100,"outputTokens":10,"totalTokens":110,"modelCalls":1}},"_meta":{"agentTimestampMs":1796391001500,"modelId":"grok-4.7"}}}"#,
                "\n",
                r#"{"method":"session/update","params":{"sessionId":"session-1","update":{"sessionUpdate":"turn_completed","promptId":"distinct-same-total","usage":{"inputTokens":90,"outputTokens":20,"totalTokens":110,"modelCalls":1}},"_meta":{"agentTimestampMs":1796391000000,"modelId":"grok-4.5"}}}"#,
            ),
            None,
            None,
        );

        let ah_msgs = parse_grok_file(&usage_path);
        let legacy_msgs = parse_grok_file(&updates_path);

        let mut combined = legacy_msgs.clone();
        combined.extend(ah_msgs.clone());
        let without_unified = prefer_unified_log_messages(combined);

        // Both duplicates collapse; distinct legacy turn (110) + 3 agent-host rows (340 + 110) remain.
        assert_eq!(without_unified.len(), 4);
        assert_eq!(
            without_unified
                .iter()
                .filter(|m| is_agent_host_usage_message(m))
                .count(),
            3
        );
        assert_eq!(
            without_unified
                .iter()
                .filter(|m| !is_agent_host_usage_message(m))
                .count(),
            1
        );
        assert_eq!(
            without_unified
                .iter()
                .map(|m| m.tokens.total())
                .sum::<i64>(),
            560
        );
        assert_eq!(
            without_unified.iter().map(|m| m.message_count).sum::<i32>(),
            5
        );
        // Partial agent-host cost ($0.50 on grok-4.7) keeps its exact amount while the
        // remaining $0.25 of legacy's $0.75 bill fills the unpriced grok-4.5 row.
        let ah_47 = without_unified
            .iter()
            .find(|m| {
                is_agent_host_usage_message(m) && m.model_id == "grok-4.7" && m.message_count == 2
            })
            .unwrap();
        let ah_45 = without_unified
            .iter()
            .find(|m| is_agent_host_usage_message(m) && m.model_id == "grok-4.5")
            .unwrap();
        assert!(ah_47.has_authoritative_cost() && (ah_47.cost - 0.50).abs() < 1e-12);
        assert!(ah_45.has_authoritative_cost() && (ah_45.cost - 0.25).abs() < 1e-12);

        // Across all 3 sources: unified covers the 3-call multi-model turn and receives the
        // full $0.75 reported cost from legacy (since agent-host only had partial per-model cost),
        // while the uncovered single-call agent-host turn and distinct legacy turn remain.
        let (_temp_u, unified_path) = write_unified_fixture(concat!(
            r#"{"ts":"2026-12-04T13:28:34Z","pid":7,"sid":"session-1","msg":"shell.turn.inference_done","ctx":{"loop_index":1,"prompt_tokens":100,"cached_prompt_tokens":20,"completion_tokens":10,"reasoning_tokens":2}}"#,
            "\n",
            r#"{"ts":"2026-12-04T13:28:35Z","pid":7,"sid":"session-1","msg":"shell.turn.inference_done","ctx":{"loop_index":2,"prompt_tokens":100,"cached_prompt_tokens":40,"completion_tokens":15,"reasoning_tokens":4}}"#,
            "\n",
            r#"{"ts":"2026-12-04T13:28:36Z","pid":7,"sid":"session-1","msg":"shell.turn.inference_done","ctx":{"loop_index":3,"prompt_tokens":100,"cached_prompt_tokens":40,"completion_tokens":15,"reasoning_tokens":4}}"#,
        ));
        let mut all_three = legacy_msgs;
        all_three.extend(ah_msgs);
        all_three.extend(parse_grok_file(&unified_path));
        let with_unified = prefer_unified_log_messages(all_three);

        // 3 unified calls (340) + 1 uncovered agent-host turn (110) + 1 distinct legacy (110).
        assert_eq!(with_unified.len(), 5);
        let unified_rows: Vec<&UnifiedMessage> = with_unified
            .iter()
            .filter(|m| is_unified_log_message(m))
            .collect();
        assert_eq!(unified_rows.len(), 3);
        assert!(unified_rows.iter().all(|m| m.has_authoritative_cost()));
        assert!((unified_rows.iter().map(|m| m.cost).sum::<f64>() - 0.75).abs() < 1e-12);
        assert_eq!(
            with_unified.iter().map(|m| m.tokens.total()).sum::<i64>(),
            560
        );
        assert_eq!(with_unified.iter().map(|m| m.message_count).sum::<i32>(), 5);
    }

    #[test]
    fn unified_log_enriches_workspace_and_model_from_agent_host_meta() {
        let temp = tempfile::TempDir::new().unwrap();
        let logs_dir = temp.path().join(".grok/logs");
        let agent_host_dir = temp
            .path()
            .join(".grok/agent-host/sessions/agent-host-sess");
        std::fs::create_dir_all(&logs_dir).unwrap();
        std::fs::create_dir_all(&agent_host_dir).unwrap();
        std::fs::write(
            agent_host_dir.join("meta.json"),
            r#"{"sessionId":"agent-host-sess","workspacePaths":["/tmp/agent-host-ws"]}"#,
        )
        .unwrap();
        std::fs::write(agent_host_dir.join("grok-session-model"), "grok-4.7\n").unwrap();

        let unified_path = logs_dir.join("unified.jsonl");
        std::fs::write(
            &unified_path,
            r#"{"ts":"2026-12-04T13:00:00Z","pid":42,"sid":"agent-host-sess","msg":"shell.turn.inference_done","ctx":{"loop_index":1,"prompt_tokens":100,"cached_prompt_tokens":40,"completion_tokens":20,"reasoning_tokens":5}}"#,
        )
        .unwrap();

        let messages = parse_grok_unified_log_file(&unified_path);
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].model_id, "grok-4.7");
        assert_eq!(
            messages[0].workspace_key.as_deref(),
            Some("/tmp/agent-host-ws")
        );
        assert_eq!(
            messages[0].workspace_label.as_deref(),
            Some("agent-host-ws")
        );
    }

    fn write_legacy_fixture_for_session(
        session_id: &str,
        updates_jsonl: &str,
    ) -> (tempfile::TempDir, PathBuf) {
        let temp = tempfile::TempDir::new().unwrap();
        let session_dir = temp
            .path()
            .join(".grok")
            .join("sessions")
            .join("%2Ftmp%2Fproject")
            .join(session_id);
        std::fs::create_dir_all(&session_dir).unwrap();
        let updates_path = session_dir.join("updates.jsonl");
        std::fs::write(&updates_path, updates_jsonl).unwrap();
        (temp, updates_path)
    }

    fn three_source_permutations(
        legacy: &[UnifiedMessage],
        agent_host: &[UnifiedMessage],
        unified: &[UnifiedMessage],
    ) -> [Vec<UnifiedMessage>; 6] {
        let concat = |a: &[UnifiedMessage], b: &[UnifiedMessage], c: &[UnifiedMessage]| {
            let mut out = Vec::with_capacity(a.len() + b.len() + c.len());
            out.extend_from_slice(a);
            out.extend_from_slice(b);
            out.extend_from_slice(c);
            out
        };
        [
            concat(legacy, agent_host, unified),
            concat(legacy, unified, agent_host),
            concat(agent_host, legacy, unified),
            concat(agent_host, unified, legacy),
            concat(unified, legacy, agent_host),
            concat(unified, agent_host, legacy),
        ]
    }

    #[test]
    fn selector_deduplicates_three_sources_single_call_with_differing_timestamps() {
        let (_temp_ah, usage_path) = write_agent_host_fixture(
            "three-source-single",
            r#"{"sessionId":"three-source-single","updatedAt":"2026-12-04T13:00:01.250Z","session":{"inputTokens":40460,"outputTokens":1777,"cachedReadTokens":16256,"reasoningTokens":1252,"totalTokens":42237,"modelCalls":1,"primaryModelId":"grok-4.7"},"turns":[{"turnNumber":1,"endedAt":"2026-12-04T13:00:01.250Z","turnId":"t1","inputTokens":40460,"outputTokens":1777,"cachedReadTokens":16256,"reasoningTokens":1252,"totalTokens":42237,"modelCalls":1,"primaryModelId":"grok-4.7"}]}"#,
            None,
            None,
        );
        let (_temp_ah_cost, usage_with_cost_path) = write_agent_host_fixture(
            "three-source-single",
            r#"{"sessionId":"three-source-single","updatedAt":"2026-12-04T13:00:01.250Z","session":{"inputTokens":40460,"outputTokens":1777,"cachedReadTokens":16256,"reasoningTokens":1252,"totalTokens":42237,"modelCalls":1,"primaryModelId":"grok-4.7-build"},"turns":[{"turnNumber":1,"endedAt":"2026-12-04T13:00:01.250Z","turnId":"t1","inputTokens":40460,"outputTokens":1777,"cachedReadTokens":16256,"reasoningTokens":1252,"totalTokens":42237,"modelCalls":1,"costUsdTicks":2000000000,"primaryModelId":"grok-4.7-build"}]}"#,
            None,
            None,
        );
        let (_temp_u, unified_path) = write_unified_fixture(
            r#"{"ts":"2026-12-04T13:00:00.000Z","pid":9,"sid":"three-source-single","msg":"shell.turn.inference_done","ctx":{"loop_index":1,"prompt_tokens":40460,"cached_prompt_tokens":16256,"completion_tokens":1777,"reasoning_tokens":1252}}"#,
        );
        let (_temp_leg_after, updates_after_path) = write_legacy_fixture_for_session(
            "three-source-single",
            r#"{"method":"session/update","params":{"sessionId":"three-source-single","update":{"sessionUpdate":"turn_completed","promptId":"p1","usage":{"inputTokens":40460,"outputTokens":1777,"cachedReadTokens":16256,"reasoningTokens":1252,"totalTokens":42237,"modelCalls":1,"costUsdTicks":1170000000}},"_meta":{"agentTimestampMs":1796389202500,"modelId":"grok-4.7"}}}"#,
        );
        let (_temp_leg_before, updates_before_path) = write_legacy_fixture_for_session(
            "three-source-single",
            r#"{"method":"session/update","params":{"sessionId":"three-source-single","update":{"sessionUpdate":"turn_completed","promptId":"p1","usage":{"inputTokens":40460,"outputTokens":1777,"cachedReadTokens":16256,"reasoningTokens":1252,"totalTokens":42237,"modelCalls":1,"costUsdTicks":1170000000}},"_meta":{"agentTimestampMs":1796389200800,"modelId":"grok-4.7"}}}"#,
        );

        let expected_tokens = TokenBreakdown {
            input: 24_204,
            output: 525,
            cache_read: 16_256,
            reasoning: 1_252,
            ..Default::default()
        };

        let ah_msgs = parse_grok_file(&usage_path);
        let unified_msgs = parse_grok_file(&unified_path);

        for updates_path in [&updates_after_path, &updates_before_path] {
            let legacy_msgs = parse_grok_file(updates_path);

            for perm in three_source_permutations(&legacy_msgs, &ah_msgs, &unified_msgs) {
                let selected = prefer_unified_log_messages(perm);
                assert_eq!(selected.len(), 1);
                assert!(is_unified_log_message(&selected[0]));
                assert_eq!(selected[0].model_id, "grok-4.7");
                assert_eq!(selected[0].tokens, expected_tokens);
                assert_eq!(selected[0].message_count, 1);
                assert!(selected[0].has_authoritative_cost());
                assert!((selected[0].cost - 0.117).abs() < 1e-12);
            }

            let mut without_unified = legacy_msgs;
            without_unified.extend(ah_msgs.clone());
            let selected_ah = prefer_unified_log_messages(without_unified);
            assert_eq!(selected_ah.len(), 1);
            assert!(is_agent_host_usage_message(&selected_ah[0]));
            assert_eq!(selected_ah[0].tokens, expected_tokens);
            assert_eq!(selected_ah[0].message_count, 1);
            assert!(selected_ah[0].has_authoritative_cost());
            assert!((selected_ah[0].cost - 0.117).abs() < 1e-12);
        }

        // When agent-host carries its own reported cost ($0.20) and uses a variant model
        // name (`grok-4.7-build` vs legacy `grok-4.7`), all 6 permutations collapse to 1
        // unified row carrying agent-host's $0.20 cost, and 2-source collapses to agent-host.
        let ah_cost_msgs = parse_grok_file(&usage_with_cost_path);
        let legacy_msgs = parse_grok_file(&updates_after_path);
        for perm in three_source_permutations(&legacy_msgs, &ah_cost_msgs, &unified_msgs) {
            let selected = prefer_unified_log_messages(perm);
            assert_eq!(selected.len(), 1);
            assert!(is_unified_log_message(&selected[0]));
            assert!(selected[0].has_authoritative_cost());
            assert!((selected[0].cost - 0.20).abs() < 1e-12);
        }
        let mut ah_and_legacy = legacy_msgs;
        ah_and_legacy.extend(ah_cost_msgs);
        let two_source = prefer_unified_log_messages(ah_and_legacy);
        assert_eq!(two_source.len(), 1);
        assert!(is_agent_host_usage_message(&two_source[0]));
        assert!((two_source[0].cost - 0.20).abs() < 1e-12);
    }

    #[test]
    fn selector_transfers_reported_cost_for_multi_call_turn_and_keeps_agent_host_remainder() {
        let (_temp_ah_no_cost, usage_no_cost_path) = write_agent_host_fixture(
            "multi-call-partial",
            r#"{"sessionId":"multi-call-partial","updatedAt":"2026-12-04T13:05:00Z","session":{"inputTokens":950,"outputTokens":100,"cachedReadTokens":150,"reasoningTokens":20,"totalTokens":1050,"modelCalls":4,"primaryModelId":"grok-4.7"},"turns":[{"turnNumber":1,"endedAt":"2026-12-04T13:00:05Z","turnId":"t-covered","inputTokens":350,"outputTokens":40,"cachedReadTokens":50,"reasoningTokens":10,"totalTokens":390,"modelCalls":2,"primaryModelId":"grok-4.7"},{"turnNumber":2,"endedAt":"2026-12-04T13:05:00Z","turnId":"t-remainder","inputTokens":600,"outputTokens":60,"cachedReadTokens":100,"reasoningTokens":10,"totalTokens":660,"modelCalls":2,"costUsdTicks":15000000000,"primaryModelId":"grok-4.7"}]}"#,
            None,
            None,
        );
        let (_temp_ah_with_cost, usage_with_cost_path) = write_agent_host_fixture(
            "multi-call-partial",
            r#"{"sessionId":"multi-call-partial","updatedAt":"2026-12-04T13:05:00Z","session":{"inputTokens":950,"outputTokens":100,"cachedReadTokens":150,"reasoningTokens":20,"totalTokens":1050,"modelCalls":4,"primaryModelId":"grok-4.7"},"turns":[{"turnNumber":1,"endedAt":"2026-12-04T13:00:05Z","turnId":"t-covered","inputTokens":350,"outputTokens":40,"cachedReadTokens":50,"reasoningTokens":10,"totalTokens":390,"modelCalls":2,"costUsdTicks":80000000000,"primaryModelId":"grok-4.7"},{"turnNumber":2,"endedAt":"2026-12-04T13:05:00Z","turnId":"t-remainder","inputTokens":600,"outputTokens":60,"cachedReadTokens":100,"reasoningTokens":10,"totalTokens":660,"modelCalls":2,"costUsdTicks":15000000000,"primaryModelId":"grok-4.7"}]}"#,
            None,
            None,
        );
        let (_temp_legacy, updates_path) = write_legacy_fixture_for_session(
            "multi-call-partial",
            r#"{"method":"session/update","params":{"sessionId":"multi-call-partial","update":{"sessionUpdate":"turn_completed","promptId":"p-covered","usage":{"inputTokens":350,"outputTokens":40,"cachedReadTokens":50,"reasoningTokens":10,"totalTokens":390,"modelCalls":2,"costUsdTicks":80000000000}},"_meta":{"agentTimestampMs":1796389208000,"modelId":"grok-4.7"}}}"#,
        );
        // Partial unified log: covers only Turn 1 (2 calls), leaving Turn 2 only in agent-host.
        let (_temp_u, unified_path) = write_unified_fixture(concat!(
            r#"{"ts":"2026-12-04T13:00:01Z","pid":11,"sid":"multi-call-partial","msg":"shell.turn.inference_done","ctx":{"loop_index":1,"prompt_tokens":120,"cached_prompt_tokens":20,"completion_tokens":14,"reasoning_tokens":4}}"#,
            "\n",
            r#"{"ts":"2026-12-04T13:00:03Z","pid":11,"sid":"multi-call-partial","msg":"shell.turn.inference_done","ctx":{"loop_index":2,"prompt_tokens":230,"cached_prompt_tokens":30,"completion_tokens":26,"reasoning_tokens":6}}"#,
        ));

        // Verify estimator is only invoked on rows without authoritative cost (never
        // clobbering t-remainder's $1.50 reported bill) and receives attributed models.
        let estimate_by_call = |message: &mut UnifiedMessage| {
            assert!(
                !message.has_authoritative_cost(),
                "estimator must not be called on authoritative rows: {:?}",
                message.dedup_key
            );
            if message.model_id == "grok-4.7" {
                message.cost = if message.tokens.input == 100 {
                    1.0
                } else {
                    3.0
                };
                message.mark_estimated_cost();
            }
        };

        let assert_result = |messages: Vec<UnifiedMessage>| {
            assert_eq!(messages.len(), 3);

            let first = messages
                .iter()
                .find(|m| is_unified_log_message(m) && m.tokens.input == 100)
                .expect("first unified call kept");
            let second = messages
                .iter()
                .find(|m| is_unified_log_message(m) && m.tokens.input == 200)
                .expect("second unified call kept");
            let remainder = messages
                .iter()
                .find(|m| is_agent_host_usage_message(m))
                .expect("uncovered agent-host turn kept");

            assert_eq!(first.model_id, "grok-4.7");
            assert_eq!(second.model_id, "grok-4.7");
            // $8.00 reported cost splits 1:3 by list-price estimates, not 1:2 by tokens.
            assert!(first.has_authoritative_cost());
            assert!(second.has_authoritative_cost());
            assert!((first.cost - 2.0).abs() < 1e-12);
            assert!((second.cost - 6.0).abs() < 1e-12);

            assert_eq!(remainder.message_count, 2);
            assert_eq!(
                remainder.tokens,
                TokenBreakdown {
                    input: 500,
                    output: 50,
                    cache_read: 100,
                    reasoning: 10,
                    ..Default::default()
                }
            );
            assert!(remainder.has_authoritative_cost());
            assert!((remainder.cost - 1.5).abs() < 1e-12);
        };

        let legacy_msgs = parse_grok_file(&updates_path);
        let ah_no_cost_msgs = parse_grok_file(&usage_no_cost_path);
        let ah_with_cost_msgs = parse_grok_file(&usage_with_cost_path);
        let unified_msgs = parse_grok_file(&unified_path);

        // Case 1: All 6 input permutations of 3 sources (cost on legacy).
        for perm in three_source_permutations(&legacy_msgs, &ah_no_cost_msgs, &unified_msgs) {
            assert_result(prefer_unified_log_messages_with_estimates(
                perm,
                estimate_by_call,
            ));
        }

        // Case 2: Both orderings of 2 sources (cost directly on agent-host).
        let mut ah_first = ah_with_cost_msgs.clone();
        ah_first.extend(unified_msgs.clone());
        assert_result(prefer_unified_log_messages_with_estimates(
            ah_first,
            estimate_by_call,
        ));
        let mut unified_first = unified_msgs;
        unified_first.extend(ah_with_cost_msgs);
        assert_result(prefer_unified_log_messages_with_estimates(
            unified_first,
            estimate_by_call,
        ));
    }

    #[test]
    fn selector_guards_agent_host_temporal_order_clipped_unified_and_rollups() {
        let tokens = TokenBreakdown {
            input: 800,
            output: 60,
            ..Default::default()
        };
        let unified_at = |key: &str, timestamp: i64, is_turn_start: bool| {
            let mut m = test_message("s1", key);
            m.timestamp = timestamp;
            m.tokens = tokens.clone();
            m.is_turn_start = is_turn_start;
            m
        };
        let ah_at = |turn_id: &str, timestamp: i64, cost: Option<f64>| {
            let mut m = test_message("s1", &format!("grok-agent-host:s1:turn:{turn_id}:grok-4.7"));
            m.model_id = "grok-4.7".to_string().into();
            m.timestamp = timestamp;
            m.tokens = tokens.clone();
            m.message_count = 1;
            if let Some(c) = cost {
                m.cost = c;
                m.mark_provider_reported_cost();
            }
            m
        };
        let leg_at = |prompt_id: &str, timestamp: i64, cost: Option<f64>| {
            let mut m = test_message("s1", &format!("grok:s1:prompt:{prompt_id}"));
            m.model_id = "grok-4.7".to_string().into();
            m.timestamp = timestamp;
            m.tokens = tokens.clone();
            m.message_count = 1;
            if let Some(c) = cost {
                m.cost = c;
                m.mark_provider_reported_cost();
            }
            m
        };

        // 1. Temporal guard for agent-host & legacy: earlier turns before unified_1 stay
        // intact, and later turns match their nearest preceding unified turn without
        // stealing across lanes.
        let temporal = prefer_unified_log_messages(vec![
            leg_at("early-leg", 1_700_000_000_500, Some(1.0)),
            ah_at("early-ah", 1_700_000_000_600, None),
            unified_at("grok-unified:s1:u1", 1_700_000_001_000, true),
            ah_at("t1", 1_700_000_001_200, None),
            unified_at("grok-unified:s1:u2", 1_700_000_005_000, true),
            leg_at("late-leg", 1_700_000_005_100, Some(2.0)),
        ]);
        // early-leg and early-ah represent the same pre-unified turn -> collapse to early-ah ($1.0),
        // u1 stays unpriced, u2 gets $2.0 from late-leg.
        assert_eq!(temporal.len(), 3);
        let early_ah = temporal
            .iter()
            .find(|m| m.dedup_key.as_deref() == Some("grok-agent-host:s1:turn:early-ah:grok-4.7"))
            .expect("pre-unified agent-host turn must not be claimed by later unified turn");
        assert!(early_ah.has_authoritative_cost() && (early_ah.cost - 1.0).abs() < 1e-12);
        let u1 = temporal
            .iter()
            .find(|m| m.dedup_key.as_deref() == Some("grok-unified:s1:u1"))
            .unwrap();
        assert!(!u1.has_authoritative_cost());
        let u2 = temporal
            .iter()
            .find(|m| m.dedup_key.as_deref() == Some("grok-unified:s1:u2"))
            .unwrap();
        assert!(u2.has_authoritative_cost() && (u2.cost - 2.0).abs() < 1e-12);

        // 2. Default scan order [legacy_1, legacy_2, ah_1, unified_1]: unified_1 matches
        // legacy_1 ($1.0) and ah_1, leaving uncovered legacy_2 (t=5300, $2.0) intact.
        let default_order = prefer_unified_log_messages(vec![
            leg_at("p1", 1_700_000_001_300, Some(1.0)),
            leg_at("p2", 1_700_000_005_300, Some(2.0)),
            ah_at("t1", 1_700_000_001_200, None),
            unified_at("grok-unified:s1:u1", 1_700_000_001_000, true),
        ]);
        assert_eq!(default_order.len(), 2);
        let kept_u1 = default_order
            .iter()
            .find(|m| is_unified_log_message(m))
            .unwrap();
        assert!(kept_u1.has_authoritative_cost() && (kept_u1.cost - 1.0).abs() < 1e-12);
        let kept_l2 = default_order
            .iter()
            .find(|m| m.dedup_key.as_deref() == Some("grok:s1:prompt:p2"))
            .expect("later uncovered legacy turn must stay intact");
        assert_eq!(kept_l2.timestamp, 1_700_000_005_300);
        assert!(kept_l2.has_authoritative_cost() && (kept_l2.cost - 2.0).abs() < 1e-12);

        // 3. Two covered turns with costs in different lanes (Turn 1 legacy $1, Turn 2 ah $2).
        let mixed_costs = prefer_unified_log_messages(vec![
            unified_at("grok-unified:s1:u1", 1_700_000_001_000, true),
            leg_at("p1", 1_700_000_001_100, Some(1.0)),
            unified_at("grok-unified:s1:u2", 1_700_000_005_000, true),
            ah_at("t2", 1_700_000_005_100, Some(2.0)),
        ]);
        assert_eq!(mixed_costs.len(), 2);
        let c1 = mixed_costs
            .iter()
            .find(|m| m.dedup_key.as_deref() == Some("grok-unified:s1:u1"))
            .unwrap();
        let c2 = mixed_costs
            .iter()
            .find(|m| m.dedup_key.as_deref() == Some("grok-unified:s1:u2"))
            .unwrap();
        assert!(c1.has_authoritative_cost() && (c1.cost - 1.0).abs() < 1e-12);
        assert!(c2.has_authoritative_cost() && (c2.cost - 2.0).abs() < 1e-12);

        // 4. Clipped mid-turn unified log: a clipped single-call row at the exact completion
        //    clock claims the matching agent-host row, while a distinct breakdown with the same
        //    total stays intact.
        let mut distinct_same_total = ah_at("distinct", 1_700_000_001_000, None);
        distinct_same_total.tokens = TokenBreakdown {
            input: 760,
            output: 100,
            ..Default::default()
        };
        let clipped = prefer_unified_log_messages(vec![
            unified_at("grok-unified:s1:clipped", 1_700_000_001_000, false),
            ah_at("clipped-match", 1_700_000_001_000, Some(0.5)),
            distinct_same_total,
        ]);
        assert_eq!(clipped.len(), 2);
        let clipped_u = clipped.iter().find(|m| is_unified_log_message(m)).unwrap();
        assert!(clipped_u.has_authoritative_cost() && (clipped_u.cost - 0.5).abs() < 1e-12);
        assert!(clipped
            .iter()
            .any(|m| m.dedup_key.as_deref() == Some("grok-agent-host:s1:turn:distinct:grok-4.7")));

        // 5. Multi-turn `:session-unbounded:` rollup (no explicit `updatedAt`, only
        //    `createdAtMs`) collapses against 2 unified turns (filling remaining cost
        //    after a partial legacy turn already priced u1), and yields to 2 richer
        //    per-turn legacy records.
        let mut session_rollup =
            test_message("s1", "grok-agent-host:s1:session-unbounded:grok-4.7");
        session_rollup.model_id = "grok-4.7".to_string().into();
        session_rollup.timestamp = 1_700_000_000_100; // earlier createdAtMs must not block rollup
        session_rollup.tokens = TokenBreakdown {
            input: 1_600,
            output: 120,
            ..Default::default()
        };
        session_rollup.message_count = 2;
        session_rollup.cost = 4.0;
        session_rollup.mark_provider_reported_cost();

        let rollup_partial_legacy = prefer_unified_log_messages(vec![
            session_rollup.clone(),
            leg_at("p1", 1_700_000_001_200, Some(1.0)),
            unified_at("grok-unified:s1:u1", 1_700_000_001_000, true),
            unified_at("grok-unified:s1:u2", 1_700_000_005_000, true),
        ]);
        assert_eq!(rollup_partial_legacy.len(), 2);
        assert!(rollup_partial_legacy.iter().all(is_unified_log_message));
        let ru1 = rollup_partial_legacy
            .iter()
            .find(|m| m.dedup_key.as_deref() == Some("grok-unified:s1:u1"))
            .unwrap();
        let ru2 = rollup_partial_legacy
            .iter()
            .find(|m| m.dedup_key.as_deref() == Some("grok-unified:s1:u2"))
            .unwrap();
        assert!(ru1.has_authoritative_cost() && (ru1.cost - 1.0).abs() < 1e-12);
        assert!(ru2.has_authoritative_cost() && (ru2.cost - 3.0).abs() < 1e-12);

        let rollup_vs_legacy = prefer_unified_log_messages(vec![
            session_rollup,
            leg_at("p1", 1_700_000_001_200, None),
            leg_at("p2", 1_700_000_005_200, None),
        ]);
        assert_eq!(rollup_vs_legacy.len(), 2);
        assert!(rollup_vs_legacy.iter().all(is_legacy_usage_message));
        assert!((rollup_vs_legacy.iter().map(|m| m.cost).sum::<f64>() - 4.0).abs() < 1e-12);

        // 6. A distinct `:prompt:` usage record sharing a timestamp with an agent-host turn is
        //    NOT dropped as a counter-fallback row (the agent-host lane matches usage records by
        //    token signature only), and one agent-host turn suppresses at most one fallback row
        //    at its timestamp in either input order.
        for prompt_first in [true, false] {
            let mut prompt_distinct = leg_at("distinct-prompt", 1_700_000_001_000, None);
            prompt_distinct.tokens.input = 999;
            let ah_same_clock = ah_at("same-clock", 1_700_000_001_000, None);
            let input = if prompt_first {
                vec![prompt_distinct, ah_same_clock]
            } else {
                vec![ah_same_clock, prompt_distinct]
            };
            let prompt_kept = prefer_unified_log_messages(input);
            assert_eq!(prompt_kept.len(), 2);
            assert!(prompt_kept
                .iter()
                .any(|m| m.dedup_key.as_deref() == Some("grok:s1:prompt:distinct-prompt")));
        }

        let mut fb1 = test_message("s1", "grok:s1:0");
        fb1.timestamp = 1_700_000_001_200;
        fb1.tokens.input = 50;
        let mut fb2 = test_message("s1", "grok:s1:1");
        fb2.timestamp = 1_700_000_001_200;
        fb2.tokens.input = 60;
        let mut ah_single = test_message("s1", "grok-agent-host:s1:turn:single-fb:grok-4.7");
        ah_single.model_id = "grok-4.7".to_string().into();
        ah_single.timestamp = 1_700_000_001_200;
        ah_single.tokens.input = 50;
        for order in [
            vec![fb1.clone(), fb2.clone(), ah_single.clone()],
            vec![fb2.clone(), fb1.clone(), ah_single],
        ] {
            let fb_single = prefer_unified_log_messages(order);
            assert_eq!(fb_single.len(), 2);
            assert!(fb_single
                .iter()
                .any(|m| m.dedup_key.as_deref() == Some("grok:s1:1")));
        }

        let mut ah_m1 = test_message("s1", "grok-agent-host:s1:turn:mm:grok-4.7");
        ah_m1.model_id = "grok-4.7".to_string().into();
        ah_m1.timestamp = 1_700_000_001_200;
        let mut ah_m2 = test_message("s1", "grok-agent-host:s1:turn:mm:grok-4.5");
        ah_m2.model_id = "grok-4.5".to_string().into();
        ah_m2.timestamp = 1_700_000_001_200;
        // One multi-model agent-host turn suppresses at most one fallback row at that clock.
        let fb_result = prefer_unified_log_messages(vec![fb1, fb2, ah_m1, ah_m2]);
        assert_eq!(
            fb_result
                .iter()
                .filter(|m| is_legacy_fallback_message(m))
                .count(),
            1
        );

        // 7. `agent_host_model_rows` falls back to container aggregate when `modelCalls` or
        //    per-bucket tokens disagree, and `distribute_cost_ticks` never overshoots or leaves
        //    tiny-weight rows unpriced.
        let (_temp_fb_agg, fb_agg_path) = write_agent_host_fixture(
            "model-usage-mismatch",
            r#"{"sessionId":"model-usage-mismatch","turns":[{"turnNumber":1,"endedAt":"2026-12-04T15:00:00Z","inputTokens":300,"outputTokens":0,"totalTokens":300,"modelCalls":5,"primaryModelId":"grok-4.7","modelUsage":{"grok-4.7":{"inputTokens":300,"outputTokens":0,"totalTokens":300,"modelCalls":2},"grok-4.5":{"inputTokens":0,"outputTokens":0,"totalTokens":0,"modelCalls":3}}},{"turnNumber":2,"endedAt":"2026-12-04T15:05:00Z","inputTokens":31,"outputTokens":0,"totalTokens":31,"modelCalls":4,"costUsdTicks":2,"primaryModelId":"grok-4.7","modelUsage":{"m1":{"inputTokens":10,"outputTokens":0,"totalTokens":10,"modelCalls":1},"m2":{"inputTokens":10,"outputTokens":0,"totalTokens":10,"modelCalls":1},"m3":{"inputTokens":10,"outputTokens":0,"totalTokens":10,"modelCalls":1},"m4":{"inputTokens":1,"outputTokens":0,"totalTokens":1,"modelCalls":1}}}]}"#,
            None,
            None,
        );
        let fb_agg_msgs = parse_grok_file(&fb_agg_path);
        assert_eq!(fb_agg_msgs.len(), 5);
        // Turn 1 falls back to container aggregate preserving modelCalls=5.
        assert_eq!(fb_agg_msgs[0].message_count, 5);
        // Turn 2's 4 model rows distribute 2 ticks without overshoot and mark all 4 authoritative.
        let t2_rows = &fb_agg_msgs[1..];
        assert!(t2_rows.iter().all(|m| m.has_authoritative_cost()));
        let t2_cost_sum: f64 = t2_rows.iter().map(|m| m.cost).sum();
        assert!((t2_cost_sum - 2e-10).abs() < 1e-18);
    }

    fn unified_call(
        session_id: &str,
        ts: &str,
        loop_index: i64,
        prompt: i64,
        completion: i64,
    ) -> String {
        format!(
            r#"{{"ts":"{ts}","pid":1,"sid":"{session_id}","msg":"shell.turn.inference_done","ctx":{{"loop_index":{loop_index},"prompt_tokens":{prompt},"cached_prompt_tokens":0,"completion_tokens":{completion},"reasoning_tokens":0}}}}"#
        )
    }

    fn token_and_call_totals(messages: &[UnifiedMessage]) -> (i64, i32) {
        (
            messages.iter().map(|m| m.tokens.total()).sum(),
            messages.iter().map(|m| m.message_count).sum(),
        )
    }

    fn row(
        session_id: &str,
        key: &str,
        model: &str,
        timestamp: i64,
        input: i64,
        calls: i32,
    ) -> UnifiedMessage {
        let mut message = test_message(session_id, key);
        message.model_id = model.to_string().into();
        message.timestamp = timestamp;
        message.tokens.input = input;
        message.message_count = calls;
        message
    }

    fn priced(mut message: UnifiedMessage, cost: f64) -> UnifiedMessage {
        message.cost = cost;
        message.mark_provider_reported_cost();
        message
    }

    fn cost_of(messages: &[UnifiedMessage], key: &str) -> Option<f64> {
        messages
            .iter()
            .find(|m| m.dedup_key.as_deref() == Some(key))
            .filter(|m| m.has_authoritative_cost())
            .map(|m| m.cost)
    }

    #[test]
    fn selector_keeps_only_the_uncovered_remainder_of_session_rollups_against_unified() {
        // A session-only snapshot (`turns: []`, 2 calls) with a partial unified log that holds
        // one of its calls: the logged call replaces its share of the rollup, the rest stays.
        let (_ah, usage) = write_agent_host_fixture(
            "s-roll",
            r#"{"sessionId":"s-roll","updatedAt":"2026-12-04T13:10:00Z","session":{"inputTokens":300,"outputTokens":30,"totalTokens":330,"modelCalls":2,"costUsdTicks":3300000000,"primaryModelId":"grok-4.7"},"turns":[]}"#,
            None,
            None,
        );
        let (_u, unified) =
            write_unified_fixture(&unified_call("s-roll", "2026-12-04T13:00:00Z", 1, 100, 10));
        for reverse in [false, true] {
            let mut input = parse_grok_file(&usage);
            input.extend(parse_grok_file(&unified));
            if reverse {
                input.reverse();
            }
            let out = prefer_unified_log_messages(input);
            assert_eq!(out.len(), 2);
            assert_eq!(token_and_call_totals(&out), (330, 2));
            let remainder = out
                .iter()
                .find(|m| is_agent_host_session_rollup(m))
                .expect("uncovered rollup remainder is kept");
            assert_eq!(
                (
                    remainder.tokens.input,
                    remainder.tokens.output,
                    remainder.message_count
                ),
                (200, 20, 1)
            );
            // The reported $0.33 moves with the tokens: $0.11 to the logged call, $0.22 stays.
            assert!(out.iter().all(|m| m.has_authoritative_cost()));
            assert!((remainder.cost - 0.22).abs() < 1e-12);
            assert!((out.iter().map(|m| m.cost).sum::<f64>() - 0.33).abs() < 1e-12);
        }

        // A per-turn snapshot with a 2-call session gap, and a unified log covering turn 1 and
        // only one of the gap's calls.
        let (_ah_gap, usage_gap) = write_agent_host_fixture(
            "s-gap",
            r#"{"sessionId":"s-gap","updatedAt":"2026-12-04T13:10:00Z","session":{"inputTokens":600,"outputTokens":60,"totalTokens":660,"modelCalls":3,"primaryModelId":"grok-4.7"},"turns":[{"turnId":"t1","endedAt":"2026-12-04T13:00:01Z","inputTokens":100,"outputTokens":10,"totalTokens":110,"modelCalls":1,"primaryModelId":"grok-4.7"}]}"#,
            None,
            None,
        );
        let (_u_gap, unified_gap) = write_unified_fixture(&format!(
            "{}\n{}",
            unified_call("s-gap", "2026-12-04T13:00:00Z", 1, 100, 10),
            unified_call("s-gap", "2026-12-04T13:05:00Z", 1, 200, 20),
        ));
        let mut gap_input = parse_grok_file(&usage_gap);
        gap_input.extend(parse_grok_file(&unified_gap));
        let gap_out = prefer_unified_log_messages(gap_input);
        assert_eq!(token_and_call_totals(&gap_out), (660, 3));
        let gap = gap_out
            .iter()
            .find(|m| is_agent_host_session_gap(m))
            .expect("uncovered gap remainder is kept");
        assert_eq!((gap.tokens.total(), gap.message_count), (330, 1));

        // A unified log that runs ahead of the snapshot: the rollup's two turns are logged,
        // plus a later turn the snapshot does not include yet. The rollup is fully covered.
        let (_ah_ahead, usage_ahead) = write_agent_host_fixture(
            "s-ahead",
            r#"{"sessionId":"s-ahead","updatedAt":"2026-12-04T13:06:00Z","session":{"inputTokens":300,"outputTokens":30,"totalTokens":330,"modelCalls":2,"primaryModelId":"grok-4.7"},"turns":[]}"#,
            None,
            None,
        );
        let (_u_ahead, unified_ahead) = write_unified_fixture(&format!(
            "{}\n{}\n{}",
            unified_call("s-ahead", "2026-12-04T13:00:00Z", 1, 100, 10),
            unified_call("s-ahead", "2026-12-04T13:05:00Z", 1, 200, 20),
            unified_call("s-ahead", "2026-12-04T13:07:00Z", 1, 400, 40),
        ));
        let mut ahead_input = parse_grok_file(&usage_ahead);
        ahead_input.extend(parse_grok_file(&unified_ahead));
        let ahead_out = prefer_unified_log_messages(ahead_input);
        assert_eq!(token_and_call_totals(&ahead_out), (770, 3));
        assert!(ahead_out.iter().all(is_unified_log_message));
    }

    #[test]
    fn selector_keeps_only_the_uncovered_remainder_of_session_rollups_against_legacy() {
        let rollup = || {
            let mut message = row(
                "s1",
                "grok-agent-host:s1:session:grok-4.7",
                "grok-4.7",
                1_700_000_006_000,
                300,
                2,
            );
            message.tokens.output = 30;
            priced(message, 0.33)
        };
        let legacy = |prompt: &str, timestamp: i64, input: i64| {
            let mut message = row(
                "s1",
                &format!("grok:s1:prompt:{prompt}"),
                "grok-4.7",
                timestamp,
                input,
                1,
            );
            message.tokens.output = input / 10;
            message
        };

        // Legacy records run one turn ahead of the snapshot: the rollup is fully covered.
        for reverse in [false, true] {
            let mut input = vec![
                rollup(),
                legacy("p1", 1_700_000_001_000, 100),
                legacy("p2", 1_700_000_005_000, 200),
                legacy("p3", 1_700_000_007_000, 400),
            ];
            if reverse {
                input.reverse();
            }
            let out = prefer_unified_log_messages(input);
            assert_eq!(token_and_call_totals(&out), (770, 3));
            assert!(!out.iter().any(is_agent_host_usage_message));
            // The rollup's reported cost lands on the two records it covered.
            assert!((cost_of(&out, "grok:s1:prompt:p1").unwrap() - 0.11).abs() < 1e-12);
            assert!((cost_of(&out, "grok:s1:prompt:p2").unwrap() - 0.22).abs() < 1e-12);
            assert_eq!(cost_of(&out, "grok:s1:prompt:p3"), None);
        }

        // Only one legacy record of the rollup survives: the rest of the rollup stays.
        let out = prefer_unified_log_messages(vec![rollup(), legacy("p1", 1_700_000_001_000, 100)]);
        assert_eq!(token_and_call_totals(&out), (330, 2));
        let remainder = out
            .iter()
            .find(|m| is_agent_host_session_rollup(m))
            .expect("uncovered rollup remainder is kept");
        assert_eq!(
            (remainder.tokens.total(), remainder.message_count),
            (220, 1)
        );
        assert!((remainder.cost - 0.22).abs() < 1e-12);
        assert!((cost_of(&out, "grok:s1:prompt:p1").unwrap() - 0.11).abs() < 1e-12);
    }

    #[test]
    fn agent_host_turn_bill_prices_models_that_omit_their_zero_cost() {
        // Grok omits zero per-model costs: the listed model already accounts for the whole
        // turn bill, so the other model is billed $0 instead of being estimated on top.
        let (_ah, usage) = write_agent_host_fixture(
            "s-cost",
            r#"{"sessionId":"s-cost","updatedAt":"2026-12-04T15:00:00Z","turns":[{"turnId":"t1","endedAt":"2026-12-04T14:59:00Z","inputTokens":300,"outputTokens":40,"totalTokens":340,"modelCalls":3,"costUsdTicks":5000000000,"modelUsage":{"grok-4.7":{"inputTokens":200,"outputTokens":30,"totalTokens":230,"modelCalls":2,"costUsdTicks":5000000000},"grok-4.5-mini":{"inputTokens":100,"outputTokens":10,"totalTokens":110,"modelCalls":1}}}]}"#,
            None,
            None,
        );
        let parsed = parse_grok_file(&usage);
        assert_eq!(parsed.len(), 2);
        assert!(parsed.iter().all(|m| m.has_authoritative_cost()));
        let mini = parsed
            .iter()
            .find(|m| m.model_id == "grok-4.5-mini")
            .unwrap();
        assert_eq!(mini.cost, 0.0);

        // The complete bill then moves onto the unified rows that replace the turn.
        let (_u, unified) = write_unified_fixture(&format!(
            "{}\n{}\n{}",
            unified_call("s-cost", "2026-12-04T14:58:00Z", 1, 100, 10),
            unified_call("s-cost", "2026-12-04T14:58:10Z", 2, 100, 15),
            unified_call("s-cost", "2026-12-04T14:58:20Z", 3, 100, 15),
        ));
        let mut input = parsed;
        input.extend(parse_grok_file(&unified));
        let out = prefer_unified_log_messages(input);
        assert_eq!(out.len(), 3);
        assert!(out
            .iter()
            .all(|m| is_unified_log_message(m) && m.has_authoritative_cost()));
        assert!((out.iter().map(|m| m.cost).sum::<f64>() - 0.5).abs() < 1e-12);

        // Per-model costs above the turn bill are not trusted: the bill is split instead.
        let (_ah_over, usage_over) = write_agent_host_fixture(
            "s-over",
            r#"{"sessionId":"s-over","turns":[{"turnId":"t1","endedAt":"2026-12-04T14:59:00Z","inputTokens":300,"outputTokens":40,"totalTokens":340,"modelCalls":3,"costUsdTicks":2000000000,"modelUsage":{"grok-4.7":{"inputTokens":200,"outputTokens":30,"totalTokens":230,"modelCalls":2,"costUsdTicks":5000000000},"grok-4.5":{"inputTokens":100,"outputTokens":10,"totalTokens":110,"modelCalls":1}}}]}"#,
            None,
            None,
        );
        let over = parse_grok_file(&usage_over);
        assert_eq!(over.len(), 2);
        assert!(over.iter().all(|m| m.has_authoritative_cost()));
        assert!((over.iter().map(|m| m.cost).sum::<f64>() - 0.2).abs() < 1e-12);
        assert!(over.iter().all(|m| m.cost > 0.0 && m.cost < 0.2));
    }

    #[test]
    fn agent_host_partial_cost_flags_drop_every_model_cost() {
        let (_ah, usage) = write_agent_host_fixture(
            "s-partial",
            r#"{"sessionId":"s-partial","turns":[{"turnId":"t1","endedAt":"2026-12-04T14:00:00Z","inputTokens":300,"outputTokens":30,"totalTokens":330,"modelCalls":2,"costUsdTicks":3000000000,"costIsPartial":true,"modelUsage":{"grok-4.7":{"inputTokens":200,"outputTokens":20,"totalTokens":220,"modelCalls":1,"costUsdTicks":2000000000},"grok-4.5":{"inputTokens":100,"outputTokens":10,"totalTokens":110,"modelCalls":1,"costUsdTicks":1000000000}}},{"turnId":"t2","endedAt":"2026-12-04T14:05:00Z","inputTokens":300,"outputTokens":30,"totalTokens":330,"modelCalls":2,"costUsdTicks":3000000000,"modelUsage":{"grok-4.7":{"inputTokens":200,"outputTokens":20,"totalTokens":220,"modelCalls":1,"costUsdTicks":2000000000,"costIsPartial":true},"grok-4.5":{"inputTokens":100,"outputTokens":10,"totalTokens":110,"modelCalls":1,"costUsdTicks":1000000000}}}]}"#,
            None,
            None,
        );
        let parsed = parse_grok_file(&usage);
        assert_eq!(parsed.len(), 4);
        assert!(parsed.iter().all(|m| !m.has_authoritative_cost()));
    }

    #[test]
    fn selector_moves_partly_priced_model_cost_onto_same_model_unified_rows() {
        // A multi-model agent-host turn prices grok-4.7 only and carries no turn bill.
        let ah_priced = priced(
            {
                let mut m = row(
                    "s1",
                    "grok-agent-host:s1:turn:t1:grok-4.7",
                    "grok-4.7",
                    1_700_000_002_000,
                    200,
                    2,
                );
                m.tokens.output = 30;
                m
            },
            0.5,
        );
        let mut ah_unpriced = row(
            "s1",
            "grok-agent-host:s1:turn:t1:grok-4.5",
            "grok-4.5",
            1_700_000_002_000,
            100,
            1,
        );
        ah_unpriced.tokens.output = 10;
        let unified = |key: &str, model: &str, timestamp: i64, output: i64, start: bool| {
            let mut m = row("s1", key, model, timestamp, 100, 1);
            m.tokens.output = output;
            m.is_turn_start = start;
            m
        };
        let rows = vec![
            unified("grok-unified:s1:1", "grok-4.7", 1_700_000_001_000, 15, true),
            unified(
                "grok-unified:s1:2",
                "grok-4.7",
                1_700_000_001_100,
                15,
                false,
            ),
            unified(
                "grok-unified:s1:3",
                "grok-4.5",
                1_700_000_001_200,
                10,
                false,
            ),
        ];
        let mut input = vec![ah_priced, ah_unpriced];
        input.extend(rows);
        let out = prefer_unified_log_messages(input);
        assert_eq!(out.len(), 3);
        assert!(out.iter().all(is_unified_log_message));
        let priced_sum: f64 = out
            .iter()
            .filter(|m| m.model_id == "grok-4.7")
            .inspect(|m| assert!(m.has_authoritative_cost()))
            .map(|m| m.cost)
            .sum();
        assert!((priced_sum - 0.5).abs() < 1e-12);
        assert_eq!(cost_of(&out, "grok-unified:s1:3"), None);
    }

    #[test]
    fn selector_gives_covering_unified_rows_the_model_of_a_single_model_agent_host_turn() {
        // The session switched models between turns, so no session-wide model exists.
        let mut input = vec![
            row(
                "s1",
                "grok-agent-host:s1:turn:a:grok-4.7",
                "grok-4.7",
                1_700_000_001_500,
                100,
                1,
            ),
            row(
                "s1",
                "grok-agent-host:s1:turn:b:grok-4.5",
                "grok-4.5",
                1_700_000_002_500,
                200,
                1,
            ),
            row(
                "s1",
                "grok-agent-host:s1:turn:c:grok-4.7",
                "grok-4.7",
                1_700_000_003_500,
                300,
                1,
            ),
        ];
        for (key, timestamp, input_tokens, conflicted) in [
            ("grok-unified:s1:a", 1_700_000_001_000, 100, false),
            ("grok-unified:s1:b", 1_700_000_002_000, 200, false),
            ("grok-unified:s1:c", 1_700_000_003_000, 300, true),
        ] {
            let mut m = row("s1", key, UNKNOWN_MODEL, timestamp, input_tokens, 1);
            m.is_turn_start = true;
            m.model_attribution_conflicted = conflicted;
            input.push(m);
        }
        let out = prefer_unified_log_messages(input);
        assert_eq!(out.len(), 3);
        let model_of = |key: &str| {
            out.iter()
                .find(|m| m.dedup_key.as_deref() == Some(key))
                .map(|m| m.model_id.to_string())
                .unwrap()
        };
        assert_eq!(model_of("grok-unified:s1:a"), "grok-4.7");
        assert_eq!(model_of("grok-unified:s1:b"), "grok-4.5");
        // Conflicting model evidence keeps the row unattributed.
        assert_eq!(model_of("grok-unified:s1:c"), UNKNOWN_MODEL);
    }

    #[test]
    fn select_latest_agent_host_snapshots_prefers_per_turn_rows_on_a_tie() {
        let parse = |json: &str| {
            let (temp, path) = write_agent_host_fixture("s-gap", json, None, None);
            let messages = parse_grok_file(&path);
            drop(temp);
            messages
        };
        // A backup written as turn t2 completed but before its calls moved into `turns`:
        // same total and clock as the live snapshot, so per-turn rows win the tie.
        let gap_stale = parse(
            r#"{"sessionId":"s-gap","updatedAt":"2026-12-04T13:02:00Z","session":{"inputTokens":300,"outputTokens":30,"totalTokens":330,"modelCalls":3,"primaryModelId":"grok-4.7"},"turns":[{"turnId":"t1","endedAt":"2026-12-04T13:00:00Z","inputTokens":100,"outputTokens":10,"totalTokens":110,"modelCalls":1,"primaryModelId":"grok-4.7"}]}"#,
        );
        let gap_live = parse(
            r#"{"sessionId":"s-gap","updatedAt":"2026-12-04T13:02:00Z","session":{"inputTokens":300,"outputTokens":30,"totalTokens":330,"modelCalls":3,"primaryModelId":"grok-4.7"},"turns":[{"turnId":"t1","endedAt":"2026-12-04T13:00:00Z","inputTokens":100,"outputTokens":10,"totalTokens":110,"modelCalls":1,"primaryModelId":"grok-4.7"},{"turnId":"t2","endedAt":"2026-12-04T13:02:00Z","inputTokens":200,"outputTokens":20,"totalTokens":220,"modelCalls":2,"primaryModelId":"grok-4.7"}]}"#,
        );
        assert!(gap_stale.iter().any(is_agent_host_session_gap));

        let keys = |messages: &[UnifiedMessage]| {
            let mut keys: Vec<String> = messages
                .iter()
                .filter_map(|m| m.dedup_key.clone())
                .collect();
            keys.sort();
            keys
        };
        for files in [
            vec![gap_stale.clone(), gap_live.clone()],
            vec![gap_live.clone(), gap_stale.clone()],
        ] {
            assert_eq!(
                keys(&select_latest_agent_host_snapshots(files)),
                keys(&gap_live)
            );
        }
    }

    #[test]
    fn selector_started_only_turn_claims_the_earliest_unified_turn_after_it_started() {
        // A turn still running when the snapshot was written has only `startedAt`
        // (1_700_000_002_000 ms).
        let (_ah, usage) = write_agent_host_fixture(
            "s1",
            r#"{"sessionId":"s1","turns":[{"turnId":"t1","endedAt":null,"startedAt":"2023-11-14T22:13:22Z","inputTokens":100,"outputTokens":0,"totalTokens":100,"modelCalls":1,"costUsdTicks":10000000000,"primaryModelId":"grok-4.7"}]}"#,
            None,
            None,
        );
        let started = parse_grok_file(&usage);
        assert_eq!(started.len(), 1);
        let unified = |key: &str, timestamp: i64| {
            let mut m = row("s1", key, "grok-4.7", timestamp, 100, 1);
            m.is_turn_start = true;
            m
        };
        let out = prefer_unified_log_messages(
            vec![
                unified("grok-unified:s1:before", 1_700_000_001_000),
                unified("grok-unified:s1:after", 1_700_000_003_000),
                unified("grok-unified:s1:later", 1_700_000_005_000),
            ]
            .into_iter()
            .chain(started)
            .collect(),
        );
        assert_eq!(out.len(), 3);
        assert_eq!(cost_of(&out, "grok-unified:s1:after"), Some(1.0));
        assert_eq!(cost_of(&out, "grok-unified:s1:before"), None);
        assert_eq!(cost_of(&out, "grok-unified:s1:later"), None);
    }

    #[test]
    fn selector_single_call_fallback_only_claims_clipped_single_call_rows() {
        // A row inside a complete two-call unified turn is never claimed by a single-call
        // agent-host turn that only shares its clock and tokens.
        let mut start = row(
            "s1",
            "grok-unified:s1:start",
            "grok-4.7",
            1_700_000_001_000,
            100,
            1,
        );
        start.is_turn_start = true;
        let continuation = row(
            "s1",
            "grok-unified:s1:continuation",
            "grok-4.7",
            1_700_000_002_000,
            200,
            1,
        );
        let single = row(
            "s1",
            "grok-agent-host:s1:turn:single:grok-4.7",
            "grok-4.7",
            1_700_000_002_000,
            200,
            1,
        );
        let out = prefer_unified_log_messages(vec![start, continuation, single]);
        assert_eq!(out.len(), 3);
        assert!(out
            .iter()
            .any(|m| m.dedup_key.as_deref() == Some("grok-agent-host:s1:turn:single:grok-4.7")));

        // A clipped unified row (the log starts mid-turn) cannot stand in for a two-call turn.
        let clipped = row(
            "s1",
            "grok-unified:s1:clipped",
            "grok-4.7",
            1_700_000_002_000,
            200,
            1,
        );
        let two_calls = row(
            "s1",
            "grok-agent-host:s1:turn:two:grok-4.7",
            "grok-4.7",
            1_700_000_002_000,
            200,
            2,
        );
        let out = prefer_unified_log_messages(vec![clipped, two_calls]);
        assert_eq!(out.len(), 2);
    }

    #[test]
    fn selector_pairs_legacy_records_with_same_model_agent_host_turns_first() {
        let closer_other_model = row(
            "s1",
            "grok-agent-host:s1:turn:a:grok-4.7",
            "grok-4.7",
            1_700_000_001_000,
            100,
            1,
        );
        let farther_same_model = row(
            "s1",
            "grok-agent-host:s1:turn:b:grok-4.5",
            "grok-4.5",
            1_700_000_005_000,
            100,
            1,
        );
        let legacy = priced(
            row(
                "s1",
                "grok:s1:prompt:p1",
                "grok-4.5",
                1_700_000_001_500,
                100,
                1,
            ),
            1.0,
        );
        for input in [
            vec![
                closer_other_model.clone(),
                farther_same_model.clone(),
                legacy.clone(),
            ],
            vec![
                legacy.clone(),
                farther_same_model.clone(),
                closer_other_model.clone(),
            ],
        ] {
            let out = prefer_unified_log_messages(input);
            assert_eq!(out.len(), 2);
            assert_eq!(
                cost_of(&out, "grok-agent-host:s1:turn:b:grok-4.5"),
                Some(1.0)
            );
            assert_eq!(cost_of(&out, "grok-agent-host:s1:turn:a:grok-4.7"), None);
        }
    }

    #[test]
    fn selector_splits_a_legacy_bill_across_agent_host_models_by_estimate() {
        let legacy = priced(
            row(
                "s1",
                "grok:s1:prompt:p1",
                "grok-4.7",
                1_700_000_002_000,
                200,
                2,
            ),
            4.0,
        );
        let input = vec![
            legacy,
            row(
                "s1",
                "grok-agent-host:s1:turn:t1:grok-4.7",
                "grok-4.7",
                1_700_000_002_000,
                100,
                1,
            ),
            row(
                "s1",
                "grok-agent-host:s1:turn:t1:grok-4.5",
                "grok-4.5",
                1_700_000_002_000,
                100,
                1,
            ),
        ];
        // Same tokens per model, but grok-4.7 lists at three times grok-4.5's price.
        let out = prefer_unified_log_messages_with_estimates(input, |message| {
            let rate = if message.model_id == "grok-4.7" {
                0.03
            } else {
                0.01
            };
            message.cost = message.tokens.total() as f64 * rate;
        });
        assert_eq!(out.len(), 2);
        assert!(
            (cost_of(&out, "grok-agent-host:s1:turn:t1:grok-4.7").unwrap() - 3.0).abs() < 1e-12
        );
        assert!(
            (cost_of(&out, "grok-agent-host:s1:turn:t1:grok-4.5").unwrap() - 1.0).abs() < 1e-12
        );
    }

    #[test]
    fn selector_keeps_later_exact_legacy_turn_beside_earlier_snapshot() {
        let (_ah, usage) = write_agent_host_fixture(
            "s-legacy-later",
            r#"{"sessionId":"s-legacy-later","updatedAt":"2026-12-04T13:06:00Z","session":{"inputTokens":100,"outputTokens":10,"totalTokens":110,"modelCalls":1,"costUsdTicks":5000000000,"primaryModelId":"grok-4.7"},"turns":[]}"#,
            None,
            None,
        );
        let (_legacy, updates) = write_legacy_fixture_for_session(
            "s-legacy-later",
            r#"{"method":"session/update","params":{"sessionId":"s-legacy-later","update":{"sessionUpdate":"turn_completed","promptId":"later","usage":{"inputTokens":100,"outputTokens":10,"totalTokens":110,"modelCalls":1,"costUsdTicks":3000000000}},"_meta":{"agentTimestampMs":1796389620000,"modelId":"grok-4.7"}}}"#,
        );
        let mut input = parse_grok_file(&usage);
        input.extend(parse_grok_file(&updates));
        assert_eq!(input.len(), 2);
        assert_eq!(input[1].timestamp - input[0].timestamp, 60_000);
        let out = prefer_unified_log_messages(input);
        assert_eq!(token_and_call_totals(&out), (220, 2));
        assert!(out.iter().all(UnifiedMessage::has_authoritative_cost));
        assert!((out.iter().map(|m| m.cost).sum::<f64>() - 0.8).abs() < 1e-12);
    }

    #[test]
    fn selector_uses_explicit_snapshot_clock_for_a_turn_bill_correction() {
        let (_old, old) = write_agent_host_fixture(
            "s-revised-bill",
            r#"{"sessionId":"s-revised-bill","updatedAt":"2026-12-04T13:06:00Z","turns":[{"turnId":"t1","endedAt":"2026-12-04T13:05:00Z","inputTokens":100,"totalTokens":100,"modelCalls":1,"costUsdTicks":5000000000,"primaryModelId":"grok-4.7"}]}"#,
            None,
            None,
        );
        let (_new, new) = write_agent_host_fixture(
            "s-revised-bill",
            r#"{"sessionId":"s-revised-bill","updatedAt":"2026-12-04T13:07:00Z","turns":[{"turnId":"t1","endedAt":"2026-12-04T13:05:00Z","inputTokens":100,"totalTokens":100,"modelCalls":1,"costUsdTicks":2000000000,"primaryModelId":"grok-4.7"}]}"#,
            None,
            None,
        );
        let old = parse_grok_file(&old);
        let new = parse_grok_file(&new);
        assert_eq!(old[0].timestamp, new[0].timestamp);
        for snapshots in [vec![old.clone(), new.clone()], vec![new, old]] {
            let out = select_latest_agent_host_snapshots(snapshots);
            assert_eq!(token_and_call_totals(&out), (100, 1));
            assert!(out[0].has_authoritative_cost());
            assert!((out[0].cost - 0.2).abs() < 1e-12);
        }
    }

    #[test]
    fn selector_does_not_absorb_later_unified_turn_into_earlier_snapshot_rollup() {
        // A 2-call 330-token snapshot updated at 13:06 cannot cover a separate 110-token
        // unified call starting at 13:07, even when no earlier unified log rows exist to
        // consume the snapshot first.
        let (_ah, usage) = write_agent_host_fixture(
            "s-late",
            r#"{"sessionId":"s-late","updatedAt":"2026-12-04T13:06:00Z","session":{"inputTokens":300,"outputTokens":30,"totalTokens":330,"modelCalls":2,"primaryModelId":"grok-4.7","costUsdTicks":3300000000},"turns":[]}"#,
            None,
            None,
        );
        let (_u, unified) =
            write_unified_fixture(&unified_call("s-late", "2026-12-04T13:07:00Z", 1, 100, 10));
        for reverse in [false, true] {
            let mut input = parse_grok_file(&usage);
            input.extend(parse_grok_file(&unified));
            if reverse {
                input.reverse();
            }
            let out = prefer_unified_log_messages(input);
            assert_eq!(out.len(), 2);
            assert_eq!(token_and_call_totals(&out), (440, 3));
            let rollup = out
                .iter()
                .find(|m| is_agent_host_session_rollup(m))
                .expect("earlier snapshot rollup stays intact");
            assert_eq!((rollup.tokens.total(), rollup.message_count), (330, 2));
            assert!(rollup.has_authoritative_cost() && (rollup.cost - 0.33).abs() < 1e-12);
            let later = out
                .iter()
                .find(|m| is_unified_log_message(m))
                .expect("later unified call stays intact");
            assert_eq!((later.tokens.total(), later.message_count), (110, 1));
            assert!(!later.has_authoritative_cost());
        }

        // Exact single-call signature match must also respect the snapshot's updatedAt ceiling.
        let (_ah_exact, usage_exact) = write_agent_host_fixture(
            "s-late-exact",
            r#"{"sessionId":"s-late-exact","updatedAt":"2026-12-04T13:06:00Z","session":{"inputTokens":100,"outputTokens":10,"totalTokens":110,"modelCalls":1,"primaryModelId":"grok-4.7"},"turns":[]}"#,
            None,
            None,
        );
        let (_u_exact, unified_exact) = write_unified_fixture(&unified_call(
            "s-late-exact",
            "2026-12-04T13:07:00Z",
            1,
            100,
            10,
        ));
        let mut exact_input = parse_grok_file(&usage_exact);
        exact_input.extend(parse_grok_file(&unified_exact));
        let exact_out = prefer_unified_log_messages(exact_input);
        assert_eq!(token_and_call_totals(&exact_out), (220, 2));

        // Same ceiling applies to `:session-gap` when explicit updatedAt is present.
        let (_ah_gap, usage_gap) = write_agent_host_fixture(
            "s-late-gap",
            r#"{"sessionId":"s-late-gap","updatedAt":"2026-12-04T13:06:00Z","session":{"inputTokens":300,"outputTokens":30,"totalTokens":330,"modelCalls":3,"primaryModelId":"grok-4.7"},"turns":[{"turnId":"t1","endedAt":"2026-12-04T13:04:00Z","inputTokens":100,"outputTokens":10,"totalTokens":110,"modelCalls":1,"primaryModelId":"grok-4.7"}]}"#,
            None,
            None,
        );
        let (_u_gap, unified_gap) = write_unified_fixture(&format!(
            "{}\n{}",
            unified_call("s-late-gap", "2026-12-04T13:03:59Z", 1, 100, 10),
            unified_call("s-late-gap", "2026-12-04T13:07:00Z", 1, 100, 10),
        ));
        let mut gap_input = parse_grok_file(&usage_gap);
        gap_input.extend(parse_grok_file(&unified_gap));
        let gap_out = prefer_unified_log_messages(gap_input);
        assert_eq!(token_and_call_totals(&gap_out), (440, 4));
        let gap = gap_out
            .iter()
            .find(|m| is_agent_host_session_gap(m))
            .expect("earlier session-gap stays untouched");
        assert_eq!((gap.tokens.total(), gap.message_count), (220, 2));

        // Without any explicit updatedAt (only meta.json createdAtMs), the rollup stays
        // unbounded so an earlier session creation timestamp does not block deduplication.
        let (_ah_unbounded, usage_unbounded) = write_agent_host_fixture(
            "s-no-updated",
            r#"{"sessionId":"s-no-updated","session":{"inputTokens":100,"outputTokens":10,"totalTokens":110,"modelCalls":1,"primaryModelId":"grok-4.7"},"turns":[]}"#,
            Some(r#"{"sessionId":"s-no-updated","createdAt":"2026-12-04T13:00:00Z"}"#),
            None,
        );
        let (_u_unbounded, unified_unbounded) = write_unified_fixture(&unified_call(
            "s-no-updated",
            "2026-12-04T13:07:00Z",
            1,
            100,
            10,
        ));
        let mut unbounded_input = parse_grok_file(&usage_unbounded);
        unbounded_input.extend(parse_grok_file(&unified_unbounded));
        let unbounded_out = prefer_unified_log_messages(unbounded_input);
        assert_eq!(token_and_call_totals(&unbounded_out), (110, 1));
        assert!(unbounded_out.iter().all(is_unified_log_message));
    }

    #[test]
    fn agent_host_preserves_complete_reconcilable_session_bill_without_double_counting() {
        let parse = |sid: &str, json: &str| {
            let (temp, path) = write_agent_host_fixture(sid, json, None, None);
            let msgs = parse_grok_file(&path);
            drop(temp);
            msgs
        };

        // 1. Complete $0.50 session whose single listed turn matches tokens and call count
        //    without its own price preserves the $0.50 bill (and carries it to unified rows).
        let single_unpriced = parse(
            "s-bill-single",
            r#"{"sessionId":"s-bill-single","updatedAt":"2026-12-04T13:05:00Z","session":{"inputTokens":100,"outputTokens":10,"totalTokens":110,"modelCalls":1,"primaryModelId":"grok-4.7","costUsdTicks":5000000000},"turns":[{"turnId":"t1","endedAt":"2026-12-04T13:05:00Z","inputTokens":100,"outputTokens":10,"totalTokens":110,"modelCalls":1,"primaryModelId":"grok-4.7"}]}"#,
        );
        assert_eq!(single_unpriced.len(), 1);
        assert!(single_unpriced[0].has_authoritative_cost());
        assert!((single_unpriced[0].cost - 0.50).abs() < 1e-12);

        let (_u, unified) = write_unified_fixture(&unified_call(
            "s-bill-single",
            "2026-12-04T13:04:59Z",
            1,
            100,
            10,
        ));
        let mut combined = single_unpriced;
        combined.extend(parse_grok_file(&unified));
        let unified_out = prefer_unified_log_messages(combined);
        assert_eq!(unified_out.len(), 1);
        assert!(is_unified_log_message(&unified_out[0]));
        assert!(unified_out[0].has_authoritative_cost());
        assert!((unified_out[0].cost - 0.50).abs() < 1e-12);

        // 2. Already-priced turn matching the session bill keeps $0.50 (never double-counted).
        let already_priced = parse(
            "s-bill-same",
            r#"{"sessionId":"s-bill-same","session":{"inputTokens":100,"outputTokens":10,"totalTokens":110,"modelCalls":1,"primaryModelId":"grok-4.7","costUsdTicks":5000000000},"turns":[{"turnId":"t1","endedAt":"2026-12-04T13:05:00Z","inputTokens":100,"outputTokens":10,"totalTokens":110,"modelCalls":1,"primaryModelId":"grok-4.7","costUsdTicks":5000000000}]}"#,
        );
        assert_eq!(already_priced.len(), 1);
        assert!(already_priced[0].has_authoritative_cost());
        assert!((already_priced[0].cost - 0.50).abs() < 1e-12);

        // 3. One priced turn ($0.30) + one unpriced turn reconciling to a $0.50 session bill
        //    preserves $0.30 and fills the remaining $0.20 on the unpriced turn.
        let mixed_turns = parse(
            "s-bill-mixed",
            r#"{"sessionId":"s-bill-mixed","session":{"inputTokens":300,"outputTokens":30,"totalTokens":330,"modelCalls":2,"primaryModelId":"grok-4.7","costUsdTicks":5000000000},"turns":[{"turnId":"t1","endedAt":"2026-12-04T13:01:00Z","inputTokens":100,"outputTokens":10,"totalTokens":110,"modelCalls":1,"primaryModelId":"grok-4.7","costUsdTicks":3000000000},{"turnId":"t2","endedAt":"2026-12-04T13:02:00Z","inputTokens":200,"outputTokens":20,"totalTokens":220,"modelCalls":1,"primaryModelId":"grok-4.7"}]}"#,
        );
        assert_eq!(mixed_turns.len(), 2);
        assert!(mixed_turns.iter().all(|m| m.has_authoritative_cost()));
        assert!((mixed_turns[0].cost - 0.30).abs() < 1e-12);
        assert!((mixed_turns[1].cost - 0.20).abs() < 1e-12);

        // 4. When the priced turn already covers the full $0.50 session bill, the other turn
        //    becomes $0.00 authoritative instead of being re-estimated on top.
        let full_plus_zero = parse(
            "s-bill-zero",
            r#"{"sessionId":"s-bill-zero","session":{"inputTokens":300,"outputTokens":30,"totalTokens":330,"modelCalls":2,"primaryModelId":"grok-4.7","costUsdTicks":5000000000},"turns":[{"turnId":"t1","endedAt":"2026-12-04T13:01:00Z","inputTokens":100,"outputTokens":10,"totalTokens":110,"modelCalls":1,"primaryModelId":"grok-4.7","costUsdTicks":5000000000},{"turnId":"t2","endedAt":"2026-12-04T13:02:00Z","inputTokens":200,"outputTokens":20,"totalTokens":220,"modelCalls":1,"primaryModelId":"grok-4.7"}]}"#,
        );
        assert_eq!(full_plus_zero.len(), 2);
        assert!(full_plus_zero.iter().all(|m| m.has_authoritative_cost()));
        assert!((full_plus_zero[0].cost - 0.50).abs() < 1e-12);
        assert_eq!(full_plus_zero[1].cost, 0.0);

        // 5. Priced turn ($0.20) + unpriced session-gap reconciling to $0.50 session bill.
        let turn_plus_gap = parse(
            "s-bill-gap",
            r#"{"sessionId":"s-bill-gap","updatedAt":"2026-12-04T13:05:00Z","session":{"inputTokens":300,"outputTokens":30,"totalTokens":330,"modelCalls":3,"primaryModelId":"grok-4.7","costUsdTicks":5000000000},"turns":[{"turnId":"t1","endedAt":"2026-12-04T13:01:00Z","inputTokens":100,"outputTokens":10,"totalTokens":110,"modelCalls":1,"primaryModelId":"grok-4.7","costUsdTicks":2000000000}]}"#,
        );
        assert_eq!(turn_plus_gap.len(), 2);
        assert!(turn_plus_gap.iter().all(|m| m.has_authoritative_cost()));
        assert!((turn_plus_gap[0].cost - 0.20).abs() < 1e-12);
        assert!(is_agent_host_session_gap(&turn_plus_gap[1]));
        assert!((turn_plus_gap[1].cost - 0.30).abs() < 1e-12);

        // 6. Partial/incomplete bills (on session, session.modelUsage, or turn, or partial
        //    modelUsage fallback) are never treated as complete.
        for (sid, json) in [
            (
                "s-partial-flag",
                r#"{"sessionId":"s-partial-flag","session":{"inputTokens":100,"outputTokens":10,"totalTokens":110,"modelCalls":1,"primaryModelId":"grok-4.7","costUsdTicks":5000000000,"costIsPartial":true},"turns":[{"turnId":"t1","endedAt":"2026-12-04T13:05:00Z","inputTokens":100,"outputTokens":10,"totalTokens":110,"modelCalls":1,"primaryModelId":"grok-4.7"}]}"#,
            ),
            (
                "s-incomplete-flag",
                r#"{"sessionId":"s-incomplete-flag","session":{"inputTokens":100,"outputTokens":10,"totalTokens":110,"modelCalls":1,"primaryModelId":"grok-4.7","costUsdTicks":5000000000,"usageIsIncomplete":true},"turns":[{"turnId":"t1","endedAt":"2026-12-04T13:05:00Z","inputTokens":100,"outputTokens":10,"totalTokens":110,"modelCalls":1,"primaryModelId":"grok-4.7"}]}"#,
            ),
            (
                "s-turn-partial",
                r#"{"sessionId":"s-turn-partial","session":{"inputTokens":100,"outputTokens":10,"totalTokens":110,"modelCalls":1,"primaryModelId":"grok-4.7","costUsdTicks":5000000000},"turns":[{"turnId":"t1","endedAt":"2026-12-04T13:05:00Z","inputTokens":100,"outputTokens":10,"totalTokens":110,"modelCalls":1,"primaryModelId":"grok-4.7","costIsPartial":true}]}"#,
            ),
            (
                "s-partial-models",
                r#"{"sessionId":"s-partial-models","session":{"inputTokens":200,"outputTokens":20,"totalTokens":220,"modelCalls":2,"modelUsage":{"grok-4.7":{"inputTokens":100,"outputTokens":10,"totalTokens":110,"modelCalls":1,"costUsdTicks":5000000000},"grok-4.5":{"inputTokens":100,"outputTokens":10,"totalTokens":110,"modelCalls":1}}},"turns":[{"turnId":"t1","endedAt":"2026-12-04T13:05:00Z","inputTokens":200,"outputTokens":20,"totalTokens":220,"modelCalls":2,"primaryModelId":"grok-4.7"}]}"#,
            ),
            (
                "s-call-mismatch",
                r#"{"sessionId":"s-call-mismatch","session":{"inputTokens":100,"outputTokens":10,"totalTokens":110,"modelCalls":2,"primaryModelId":"grok-4.7","costUsdTicks":5000000000},"turns":[{"turnId":"t1","endedAt":"2026-12-04T13:05:00Z","inputTokens":100,"outputTokens":10,"totalTokens":110,"modelCalls":1,"primaryModelId":"grok-4.7"}]}"#,
            ),
            (
                "s-token-mismatch",
                r#"{"sessionId":"s-token-mismatch","session":{"inputTokens":100,"outputTokens":10,"totalTokens":110,"modelCalls":1,"primaryModelId":"grok-4.7","costUsdTicks":5000000000},"turns":[{"turnId":"t1","endedAt":"2026-12-04T13:05:00Z","inputTokens":200,"outputTokens":20,"totalTokens":220,"modelCalls":1,"primaryModelId":"grok-4.7"}]}"#,
            ),
        ] {
            let parsed = parse(sid, json);
            assert!(
                parsed.iter().all(|m| !m.has_authoritative_cost()),
                "unexpected authoritative cost for {sid}"
            );
        }
    }

    #[test]
    fn agent_host_reconciles_all_priced_models_and_preserves_trustworthy_model_prices() {
        // 1. Two priced model rows summing to $0.60 on a complete $0.50 turn reconcile to $0.50.
        let (_ah_over, usage_over) = write_agent_host_fixture(
            "s-all-over",
            r#"{"sessionId":"s-all-over","updatedAt":"2026-12-04T15:00:00Z","turns":[{"turnId":"t1","endedAt":"2026-12-04T14:59:00Z","inputTokens":200,"outputTokens":20,"totalTokens":220,"modelCalls":2,"costUsdTicks":5000000000,"modelUsage":{"grok-4.7":{"inputTokens":100,"outputTokens":10,"totalTokens":110,"modelCalls":1,"costUsdTicks":3000000000},"grok-4.5":{"inputTokens":100,"outputTokens":10,"totalTokens":110,"modelCalls":1,"costUsdTicks":3000000000}}}]}"#,
            None,
            None,
        );
        let parsed_over = parse_grok_file(&usage_over);
        assert_eq!(parsed_over.len(), 2);
        assert!(parsed_over.iter().all(|m| m.has_authoritative_cost()));
        assert!((parsed_over.iter().map(|m| m.cost).sum::<f64>() - 0.50).abs() < 1e-12);

        // Because the reconciled per-model split was not trustworthy, covering unified rows
        // identifying both models split the $0.50 turn total by their list-price estimates.
        let unified_row =
            |sid: &str, key: &str, model: &str, ts: i64, input: i64, output: i64, start: bool| {
                let mut m = row(sid, key, model, ts, input, 1);
                m.tokens.output = output;
                m.is_turn_start = start;
                m
            };
        let mut reconciled_input = parsed_over;
        reconciled_input.extend([
            unified_row(
                "s-all-over",
                "grok-unified:s-all-over:1",
                "grok-4.7",
                1_796_396_330_000,
                100,
                10,
                true,
            ),
            unified_row(
                "s-all-over",
                "grok-unified:s-all-over:2",
                "grok-4.5",
                1_796_396_335_000,
                100,
                10,
                false,
            ),
        ]);
        let reconciled_out = prefer_unified_log_messages_with_estimates(reconciled_input, |m| {
            let rate = if m.model_id == "grok-4.7" { 0.04 } else { 0.01 };
            m.cost = m.tokens.total() as f64 * rate;
        });
        assert_eq!(reconciled_out.len(), 2);
        assert!(
            (cost_of(&reconciled_out, "grok-unified:s-all-over:1").unwrap() - 0.40).abs() < 1e-12
        );
        assert!(
            (cost_of(&reconciled_out, "grok-unified:s-all-over:2").unwrap() - 0.10).abs() < 1e-12
        );

        // 2. Under-billed all-priced model rows ($0.40 total) on a $0.50 turn also reconcile.
        let (_ah_under, usage_under) = write_agent_host_fixture(
            "s-all-under",
            r#"{"sessionId":"s-all-under","turns":[{"turnId":"t1","endedAt":"2026-12-04T14:59:00Z","inputTokens":200,"outputTokens":20,"totalTokens":220,"modelCalls":2,"costUsdTicks":5000000000,"modelUsage":{"grok-4.7":{"inputTokens":100,"outputTokens":10,"totalTokens":110,"modelCalls":1,"costUsdTicks":2000000000},"grok-4.5":{"inputTokens":100,"outputTokens":10,"totalTokens":110,"modelCalls":1,"costUsdTicks":2000000000}}}]}"#,
            None,
            None,
        );
        let parsed_under = parse_grok_file(&usage_under);
        assert_eq!(parsed_under.len(), 2);
        assert!((parsed_under.iter().map(|m| m.cost).sum::<f64>() - 0.50).abs() < 1e-12);

        // 3. Trustworthy per-model prices (including an inferred $0.00 row) are preserved
        //    when surviving unified rows identify the same models, even with non-zero
        //    list-price estimates or a concurrent legacy turn bill.
        let (_ah_zero, usage_zero) = write_agent_host_fixture(
            "s-zero-model",
            r#"{"sessionId":"s-zero-model","updatedAt":"2026-12-04T15:00:00Z","turns":[{"turnId":"t1","endedAt":"2026-12-04T14:59:00Z","inputTokens":300,"outputTokens":40,"totalTokens":340,"modelCalls":3,"costUsdTicks":5000000000,"modelUsage":{"grok-4.7":{"inputTokens":200,"outputTokens":30,"totalTokens":230,"modelCalls":2,"costUsdTicks":5000000000},"grok-4.5-mini":{"inputTokens":100,"outputTokens":10,"totalTokens":110,"modelCalls":1}}}]}"#,
            None,
            None,
        );
        let mut legacy_same = row(
            "s-zero-model",
            "grok:s-zero-model:prompt:p1",
            "grok-4.7",
            1_796_396_340_000,
            300,
            3,
        );
        legacy_same.tokens.output = 40;
        let legacy_same = priced(legacy_same, 0.50);

        let mut zero_input = parse_grok_file(&usage_zero);
        zero_input.push(legacy_same);
        zero_input.extend([
            unified_row(
                "s-zero-model",
                "grok-unified:s-zero-model:1",
                "grok-4.7",
                1_796_396_330_000,
                100,
                15,
                true,
            ),
            unified_row(
                "s-zero-model",
                "grok-unified:s-zero-model:2",
                "grok-4.7",
                1_796_396_331_000,
                100,
                15,
                false,
            ),
            unified_row(
                "s-zero-model",
                "grok-unified:s-zero-model:3",
                "grok-4.5-mini",
                1_796_396_332_000,
                100,
                10,
                false,
            ),
        ]);
        let zero_out = prefer_unified_log_messages_with_estimates(zero_input, |m| {
            m.cost = m.tokens.total() as f64 * 0.01;
        });
        assert_eq!(zero_out.len(), 3);
        assert!(zero_out
            .iter()
            .all(|m| is_unified_log_message(m) && m.has_authoritative_cost()));
        let g47_sum: f64 = zero_out
            .iter()
            .filter(|m| m.model_id == "grok-4.7")
            .map(|m| m.cost)
            .sum();
        assert!((g47_sum - 0.50).abs() < 1e-12);
        assert_eq!(cost_of(&zero_out, "grok-unified:s-zero-model:3"), Some(0.0));

        // 4. Two explicitly priced models ($0.40 + $0.10 = $0.50) keep their exact per-model
        //    bills when unified rows identify both models, and fall back to the full $0.50
        //    bill when unified rows only carry a single session-fallback model.
        let (_ah_exact, usage_exact) = write_agent_host_fixture(
            "s-exact-models",
            r#"{"sessionId":"s-exact-models","updatedAt":"2026-12-04T15:00:00Z","turns":[{"turnId":"t1","endedAt":"2026-12-04T14:59:00Z","inputTokens":200,"outputTokens":20,"totalTokens":220,"modelCalls":2,"costUsdTicks":5000000000,"modelUsage":{"grok-4.7":{"inputTokens":100,"outputTokens":10,"totalTokens":110,"modelCalls":1,"costUsdTicks":4000000000},"grok-4.5":{"inputTokens":100,"outputTokens":10,"totalTokens":110,"modelCalls":1,"costUsdTicks":1000000000}}}]}"#,
            None,
            None,
        );
        let parsed_exact = parse_grok_file(&usage_exact);
        let mut exact_same_models = parsed_exact.clone();
        exact_same_models.extend([
            unified_row(
                "s-exact-models",
                "grok-unified:s-exact-models:1",
                "grok-4.7",
                1_796_396_330_000,
                100,
                10,
                true,
            ),
            unified_row(
                "s-exact-models",
                "grok-unified:s-exact-models:2",
                "grok-4.5",
                1_796_396_331_000,
                100,
                10,
                false,
            ),
        ]);
        let exact_out = prefer_unified_log_messages_with_estimates(exact_same_models, |m| {
            m.cost = m.tokens.total() as f64 * 0.01;
        });
        assert!(
            (cost_of(&exact_out, "grok-unified:s-exact-models:1").unwrap() - 0.40).abs() < 1e-12
        );
        assert!(
            (cost_of(&exact_out, "grok-unified:s-exact-models:2").unwrap() - 0.10).abs() < 1e-12
        );

        let mut single_fallback_model = parsed_exact;
        single_fallback_model.extend([
            unified_row(
                "s-exact-models",
                "grok-unified:s-exact-models:1",
                "grok-4.7",
                1_796_396_330_000,
                100,
                10,
                true,
            ),
            unified_row(
                "s-exact-models",
                "grok-unified:s-exact-models:2",
                "grok-4.7",
                1_796_396_331_000,
                100,
                10,
                false,
            ),
        ]);
        let fallback_out = prefer_unified_log_messages(single_fallback_model);
        assert_eq!(fallback_out.len(), 2);
        assert!(fallback_out.iter().all(|m| m.has_authoritative_cost()));
        assert!((fallback_out.iter().map(|m| m.cost).sum::<f64>() - 0.50).abs() < 1e-12);

        // 5. Multi-model `:session:` rollup with trustworthy per-model prices ($0.50 / $0.00)
        //    fills only the remaining share of grok-4.7 when an earlier turn already priced
        //    one grok-4.7 unified row at $0.20, while keeping grok-4.5-mini at $0.00.
        let mut s_g47 = row(
            "s-roll",
            "grok-agent-host:s-roll:session:grok-4.7",
            "grok-4.7",
            1_700_000_005_000,
            200,
            2,
        );
        s_g47.tokens.output = 20;
        let mut s_mini = row(
            "s-roll",
            "grok-agent-host:s-roll:session:grok-4.5-mini",
            "grok-4.5-mini",
            1_700_000_005_000,
            100,
            1,
        );
        s_mini.tokens.output = 10;
        let mut leg_t1 = row(
            "s-roll",
            "grok:s-roll:prompt:p1",
            "grok-4.7",
            1_700_000_001_500,
            100,
            1,
        );
        leg_t1.tokens.output = 10;
        let rollup_out = prefer_unified_log_messages_with_estimates(
            vec![
                priced(s_g47, 0.50),
                priced(s_mini, 0.0),
                priced(leg_t1, 0.20),
                unified_row(
                    "s-roll",
                    "grok-unified:s-roll:1",
                    "grok-4.7",
                    1_700_000_001_000,
                    100,
                    10,
                    true,
                ),
                unified_row(
                    "s-roll",
                    "grok-unified:s-roll:2",
                    "grok-4.7",
                    1_700_000_002_000,
                    100,
                    10,
                    true,
                ),
                unified_row(
                    "s-roll",
                    "grok-unified:s-roll:3",
                    "grok-4.5-mini",
                    1_700_000_003_000,
                    100,
                    10,
                    false,
                ),
            ],
            |m| {
                m.cost = m.tokens.total() as f64 * 0.01;
            },
        );
        assert_eq!(rollup_out.len(), 3);
        assert!((cost_of(&rollup_out, "grok-unified:s-roll:1").unwrap() - 0.20).abs() < 1e-12);
        assert!((cost_of(&rollup_out, "grok-unified:s-roll:2").unwrap() - 0.30).abs() < 1e-12);
        assert_eq!(cost_of(&rollup_out, "grok-unified:s-roll:3"), Some(0.0));
    }

    #[test]
    fn review_edge_cases_bounds_session_model_bills_carryover_and_overflow() {
        // 1. Multi-call unified turn straddling snapshot updatedAt (call 1 before, call 2 after)
        //    must not be absorbed into the earlier snapshot.
        let (_ah_span, usage_span) = write_agent_host_fixture(
            "s-span",
            r#"{"sessionId":"s-span","updatedAt":"2026-12-04T13:06:00Z","session":{"inputTokens":300,"outputTokens":30,"totalTokens":330,"modelCalls":2,"primaryModelId":"grok-4.7"},"turns":[]}"#,
            None,
            None,
        );
        let (_u_span, unified_span) = write_unified_fixture(&format!(
            "{}\n{}",
            unified_call("s-span", "2026-12-04T13:05:55Z", 1, 100, 10),
            unified_call("s-span", "2026-12-04T13:07:00Z", 2, 100, 10),
        ));
        let mut span_input = parse_grok_file(&usage_span);
        span_input.extend(parse_grok_file(&unified_span));
        let span_out = prefer_unified_log_messages(span_input);
        assert_eq!(token_and_call_totals(&span_out), (550, 4));

        // 2. Bounded `:session:` rollup updated at 13:06 must not absorb a later legacy turn at
        //    13:07 (neither via partial shrink nor exact-sum drop).
        let mut bounded_rollup = row(
            "s-leg-late",
            "grok-agent-host:s-leg-late:session:grok-4.7",
            "grok-4.7",
            1_700_000_006_000,
            300,
            2,
        );
        bounded_rollup.tokens.output = 30;
        let mut late_leg = row(
            "s-leg-late",
            "grok:s-leg-late:prompt:late",
            "grok-4.7",
            1_700_000_007_000,
            100,
            1,
        );
        late_leg.tokens.output = 10;
        let leg_partial_out =
            prefer_unified_log_messages(vec![bounded_rollup.clone(), late_leg.clone()]);
        assert_eq!(token_and_call_totals(&leg_partial_out), (440, 3));

        let mut early_leg = row(
            "s-leg-late",
            "grok:s-leg-late:prompt:early",
            "grok-4.7",
            1_700_000_005_000,
            200,
            1,
        );
        early_leg.tokens.output = 20;
        let leg_exact_out = prefer_unified_log_messages(vec![bounded_rollup, early_leg, late_leg]);
        assert_eq!(token_and_call_totals(&leg_exact_out), (440, 3));

        // 3. `session.modelUsage` trustworthy per-model bills ($0.50 / $0.00) carry onto an
        //    unpriced multi-model turn and survive onto matching unified rows.
        let (_ah_sm, usage_sm) = write_agent_host_fixture(
            "s-sess-models",
            r#"{"sessionId":"s-sess-models","updatedAt":"2026-12-04T15:00:00Z","session":{"inputTokens":200,"outputTokens":20,"totalTokens":220,"modelCalls":2,"costUsdTicks":5000000000,"modelUsage":{"grok-4.7":{"inputTokens":100,"outputTokens":10,"totalTokens":110,"modelCalls":1,"costUsdTicks":5000000000},"grok-4.5-mini":{"inputTokens":100,"outputTokens":10,"totalTokens":110,"modelCalls":1}}},"turns":[{"turnId":"t1","endedAt":"2026-12-04T14:59:00Z","inputTokens":200,"outputTokens":20,"totalTokens":220,"modelCalls":2,"modelUsage":{"grok-4.7":{"inputTokens":100,"outputTokens":10,"totalTokens":110,"modelCalls":1},"grok-4.5-mini":{"inputTokens":100,"outputTokens":10,"totalTokens":110,"modelCalls":1}}}]}"#,
            None,
            None,
        );
        let parsed_sm = parse_grok_file(&usage_sm);
        assert_eq!(parsed_sm.len(), 2);
        let sm_47 = parsed_sm.iter().find(|m| m.model_id == "grok-4.7").unwrap();
        let sm_mini = parsed_sm
            .iter()
            .find(|m| m.model_id == "grok-4.5-mini")
            .unwrap();
        assert!(sm_47.has_authoritative_cost() && (sm_47.cost - 0.50).abs() < 1e-12);
        assert!(sm_mini.has_authoritative_cost() && sm_mini.cost == 0.0);

        let unified_row =
            |sid: &str, key: &str, model: &str, ts: i64, input: i64, output: i64, start: bool| {
                let mut m = row(sid, key, model, ts, input, 1);
                m.tokens.output = output;
                m.is_turn_start = start;
                m
            };
        let mut sm_input = parsed_sm;
        sm_input.extend([
            unified_row(
                "s-sess-models",
                "grok-unified:s-sess-models:1",
                "grok-4.7",
                1_796_396_330_000,
                100,
                10,
                true,
            ),
            unified_row(
                "s-sess-models",
                "grok-unified:s-sess-models:2",
                "grok-4.5-mini",
                1_796_396_331_000,
                100,
                10,
                false,
            ),
        ]);
        let sm_out = prefer_unified_log_messages_with_estimates(sm_input, |m| {
            m.cost = m.tokens.total() as f64 * 0.01;
        });
        assert!((cost_of(&sm_out, "grok-unified:s-sess-models:1").unwrap() - 0.50).abs() < 1e-12);
        assert_eq!(cost_of(&sm_out, "grok-unified:s-sess-models:2"), Some(0.0));

        // 4. Top-level `costIsPartial: true` fails closed even on session-only snapshots.
        let (_ah_root_partial, usage_root_partial) = write_agent_host_fixture(
            "s-root-partial",
            r#"{"sessionId":"s-root-partial","costIsPartial":true,"turns":[],"session":{"inputTokens":100,"outputTokens":10,"totalTokens":110,"modelCalls":1,"costUsdTicks":5000000000}}"#,
            None,
            None,
        );
        let root_partial = parse_grok_file(&usage_root_partial);
        assert_eq!(root_partial.len(), 1);
        assert!(!root_partial[0].has_authoritative_cost());

        // 5. Cross-model overflow in `shrink_agent_host_rollup` falls back to unit-total split
        //    instead of pinning the borrowed share onto the other model.
        let mut r_47 = row(
            "s-borrow",
            "grok-agent-host:s-borrow:session:grok-4.7",
            "grok-4.7",
            1_700_000_010_000,
            100,
            1,
        );
        r_47.tokens.output = 10;
        let mut r_mini = row(
            "s-borrow",
            "grok-agent-host:s-borrow:session:grok-4.5-mini",
            "grok-4.5-mini",
            1_700_000_010_000,
            100,
            1,
        );
        r_mini.tokens.output = 10;
        let borrow_out = prefer_unified_log_messages(vec![
            priced(r_47, 0.50),
            priced(r_mini, 0.0),
            unified_row(
                "s-borrow",
                "grok-unified:s-borrow:1",
                "grok-4.5-mini",
                1_700_000_001_000,
                150,
                15,
                true,
            ),
            unified_row(
                "s-borrow",
                "grok-unified:s-borrow:2",
                "grok-4.7",
                1_700_000_002_000,
                20,
                2,
                true,
            ),
        ]);
        // u1 absorbed 165 tokens (including 55 borrowed from grok-4.7) and u2 absorbed 22 tokens;
        // u1 must receive a non-zero share of the $0.35 moved cost rather than $0.00.
        let u1_cost = cost_of(&borrow_out, "grok-unified:s-borrow:1").unwrap();
        let u2_cost = cost_of(&borrow_out, "grok-unified:s-borrow:2").unwrap();
        assert!(u1_cost > 0.0 && u2_cost > 0.0);
        assert!(((u1_cost + u2_cost) - 0.35).abs() < 1e-12);

        // 6. Pass 1c (`:session-gap`) carries over a single known model onto `grok-unknown`
        //    unified rows, just like Pass 1a/1b.
        let mut gap = row(
            "s-carry",
            "grok-agent-host:s-carry:session-gap",
            "grok-4.6",
            1_700_000_010_000,
            100,
            1,
        );
        gap.tokens.output = 10;
        let carry_out = prefer_unified_log_messages(vec![
            gap,
            unified_row(
                "s-carry",
                "grok-unified:s-carry:1",
                UNKNOWN_MODEL,
                1_700_000_005_000,
                100,
                10,
                true,
            ),
        ]);
        assert_eq!(carry_out.len(), 1);
        assert_eq!(carry_out[0].model_id, "grok-4.6");

        // 7. `deduplicate_grok_messages` merges same-key duplicates by completeness and
        //    provider-reported cost regardless of scan order.
        let mut partial_priced = row(
            "s-dup",
            "grok:s-dup:prompt:p1",
            UNKNOWN_MODEL,
            1_700_000_001_000,
            100,
            1,
        );
        partial_priced.cost = 0.25;
        partial_priced.mark_provider_reported_cost();
        let richer_unpriced = row(
            "s-dup",
            "grok:s-dup:prompt:p1",
            "grok-4.7",
            1_700_000_002_000,
            200,
            2,
        );
        for order in [
            vec![partial_priced.clone(), richer_unpriced.clone()],
            vec![richer_unpriced, partial_priced],
        ] {
            let merged = deduplicate_grok_messages(order);
            assert_eq!(merged.len(), 1);
            assert_eq!(merged[0].tokens.total(), 200);
            assert_eq!(merged[0].message_count, 2);
            assert_eq!(merged[0].model_id, "grok-4.7");
            assert!(merged[0].has_authoritative_cost() && (merged[0].cost - 0.25).abs() < 1e-12);
        }
    }
}

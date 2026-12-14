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

fn extract_model_calls(usage: &Value) -> i64 {
    const CALL_KEYS: &[&str] = &["modelCalls", "model_calls", "modelCallCount"];
    let direct = CALL_KEYS
        .iter()
        .find_map(|key| extract_i64(usage.get(*key)))
        .filter(|calls| *calls > 0);
    if let Some(direct) = direct {
        return direct;
    }

    if let Some(models) = usage.get("modelUsage").and_then(Value::as_object) {
        if !models.is_empty() {
            // Like cost, a partial sum is not the aggregate's call count. Require
            // every model row and reject overflow instead of saturating to a large
            // value that would distort pricing and displayed request totals.
            let sum = models.values().try_fold(0i64, |total, entry| {
                CALL_KEYS
                    .iter()
                    .find_map(|key| extract_i64(entry.get(*key)))
                    .filter(|calls| *calls > 0)
                    .and_then(|calls| total.checked_add(calls))
            });
            if let Some(sum) = sum.filter(|sum| *sum > 0) {
                return sum;
            }
        }
    }

    1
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
pub fn parse_grok_agent_host_usage_file(path: &Path) -> Vec<UnifiedMessage> {
    if path.file_name().and_then(|name| name.to_str()) != Some("usage.json") {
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

    let metadata = read_agent_host_metadata(path, &value, session_obj);
    let session_model = session_obj
        .and_then(|session| agent_host_fallback_model(session, None))
        .or_else(|| metadata.model_id.clone());

    let mut messages = Vec::new();
    if let Some(turns) = turns {
        for (index, turn) in turns.iter().enumerate().filter(|(_, t)| t.is_object()) {
            let timestamp = first_field(turn, &["endedAt", "ended_at", "startedAt", "started_at"])
                .and_then(parse_timestamp_value)
                .unwrap_or(metadata.timestamp);
            let turn_key = first_non_empty_str(turn, &["turnId", "turn_id"])
                .or_else(|| {
                    first_field(turn, &["turnNumber", "turn_number"])
                        .and_then(|v| extract_i64(Some(v)))
                        .filter(|n| *n >= 0)
                        .map(|n| format!("turn-{n}"))
                })
                .unwrap_or_else(|| format!("turn-{}", index + 1));

            for (model_id, usage) in agent_host_model_rows(turn, session_model.as_deref()) {
                let key = format!(
                    "{AGENT_HOST_USAGE_DEDUP_PREFIX}{}:turn:{turn_key}:{model_id}",
                    metadata.session_id
                );
                messages.push(agent_host_message(
                    &metadata, model_id, timestamp, usage, key,
                ));
            }
        }
    }

    if let Some(session) = session_obj {
        if messages.is_empty() {
            for (model_id, usage) in agent_host_model_rows(session, metadata.model_id.as_deref()) {
                let key = format!(
                    "{AGENT_HOST_USAGE_DEDUP_PREFIX}{}:session:{model_id}",
                    metadata.session_id
                );
                messages.push(agent_host_message(
                    &metadata,
                    model_id,
                    metadata.timestamp,
                    usage,
                    key,
                ));
            }
        } else if let Some(session_usage) = GrokUsage::from_usage_object(session, None) {
            append_agent_host_session_gap(&metadata, session, &session_usage, &mut messages);
        }
    }

    messages
}

fn append_agent_host_session_gap(
    metadata: &GrokMetadata,
    session: &Value,
    session_usage: &GrokUsage,
    messages: &mut Vec<UnifiedMessage>,
) {
    let mut covered = TokenBreakdown::default();
    let mut covered_calls = 0i64;
    for msg in messages.iter() {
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
    let timestamp = messages
        .iter()
        .map(|msg| msg.timestamp)
        .max()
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
    messages.push(agent_host_message(
        metadata,
        model_id,
        timestamp,
        gap_usage,
        format!(
            "{AGENT_HOST_USAGE_DEDUP_PREFIX}{}:session-gap",
            metadata.session_id
        ),
    ));
}

fn agent_host_message(
    metadata: &GrokMetadata,
    model_id: String,
    timestamp: i64,
    usage: GrokUsage,
    dedup_key: String,
) -> UnifiedMessage {
    let mut message =
        message_from_tokens(metadata, model_id, timestamp, usage.tokens, dedup_key, true);
    if usage.model_calls > 0 {
        message.message_count = usage.model_calls.clamp(1, i64::from(i32::MAX)) as i32;
    }
    if let Some(ticks) = usage.cost_usd_ticks {
        message.cost = (ticks as f64) * 1e-10;
        message.mark_provider_reported_cost();
    }
    message
}

fn first_field<'a>(value: &'a Value, keys: &[&str]) -> Option<&'a Value> {
    keys.iter().find_map(|key| value.get(*key))
}

fn first_non_empty_str(value: &Value, keys: &[&str]) -> Option<String> {
    first_field(value, keys)
        .and_then(|v| extract_string(Some(v)))
        .and_then(|s| (!s.trim().is_empty()).then(|| s.trim().to_string()))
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

fn agent_host_model_rows(
    container: &Value,
    default_model: Option<&str>,
) -> Vec<(String, GrokUsage)> {
    let aggregate = GrokUsage::from_usage_object(container, None);
    let untrustworthy_cost = usage_has_untrustworthy_cost(container);

    if let Some(model_usage) = container.get("modelUsage").and_then(Value::as_object) {
        let mut keys: Vec<&String> = model_usage.keys().collect();
        keys.sort_unstable();
        let mut rows = Vec::new();
        let mut accounted = 0i64;
        for key in keys {
            let Some(mut usage) = model_usage
                .get(key)
                .and_then(|entry| GrokUsage::from_usage_object(entry, None))
            else {
                continue;
            };
            if untrustworthy_cost {
                usage.cost_usd_ticks = None;
            }
            accounted = accounted.saturating_add(usage.tokens.total());
            let model_id = match key.trim() {
                "" => UNKNOWN_MODEL.to_string(),
                trimmed => trimmed.to_string(),
            };
            rows.push((model_id, usage));
        }

        if !rows.is_empty()
            && aggregate
                .as_ref()
                .is_none_or(|agg| accounted == agg.tokens.total())
        {
            if rows.len() == 1 && rows[0].1.cost_usd_ticks.is_none() && !untrustworthy_cost {
                rows[0].1.cost_usd_ticks = aggregate.as_ref().and_then(|agg| agg.cost_usd_ticks);
            }
            return rows;
        }
    }

    aggregate
        .map(|usage| {
            let model_id = agent_host_fallback_model(container, default_model)
                .unwrap_or_else(|| UNKNOWN_MODEL.to_string());
            vec![(model_id, usage)]
        })
        .unwrap_or_default()
}

fn read_agent_host_metadata(
    usage_path: &Path,
    usage: &Value,
    session_obj: Option<&Value>,
) -> GrokMetadata {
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

    if let Some(dir) = session_dir {
        read_agent_host_dir_metadata(dir, &mut metadata);
    }
    if let Some(ts) = first_field(usage, &["updatedAt", "updated_at"])
        .or_else(|| session_obj.and_then(|s| first_field(s, &["updatedAt", "updated_at"])))
        .and_then(parse_timestamp_value)
    {
        metadata.timestamp = ts;
    }

    metadata
}

fn read_agent_host_dir_metadata(session_dir: &Path, metadata: &mut GrokMetadata) {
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
        if let Some(ts) = first_field(
            &value,
            &["updatedAtMs", "createdAtMs", "updatedAt", "createdAt"],
        )
        .and_then(parse_timestamp_value)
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
/// fingerprint. Agent-host `usage.json` and legacy `updates.jsonl` files only
/// need their own sibling metadata.
pub(crate) fn grok_related_paths(path: &Path) -> Vec<(String, PathBuf)> {
    match path.file_name().and_then(|name| name.to_str()) {
        Some("usage.json") => {
            let parent = path.parent().unwrap_or_else(|| Path::new("."));
            return ["meta.json", "grok-session-model"]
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
        related.push((
            format!("agent-host-session:{session_suffix}"),
            session_dir.clone(),
        ));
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

/// Complete unified turns keyed by their summed token breakdown and call
/// count. Each entry holds the indices of the unified rows of one such turn,
/// so a legacy aggregate that matches it can hand its reported cost to them.
fn unified_turn_coverage(
    messages: &[UnifiedMessage],
) -> HashMap<GrokAggregateCoverageKey, Vec<Vec<usize>>> {
    let mut by_session: HashMap<&str, Vec<(usize, &UnifiedMessage)>> = HashMap::new();
    for (index, message) in messages
        .iter()
        .enumerate()
        .filter(|(_, message)| is_unified_log_message(message))
    {
        by_session
            .entry(&message.session_id)
            .or_default()
            .push((index, message));
    }

    let mut coverage: HashMap<GrokAggregateCoverageKey, Vec<Vec<usize>>> = HashMap::new();
    for (session_id, mut session_messages) in by_session {
        session_messages.sort_by_key(|(_, message)| message.timestamp);
        let mut turn: Option<(TokenBreakdown, Vec<usize>)> = None;

        for (index, message) in session_messages {
            if message.is_turn_start {
                if let Some((tokens, rows)) = turn.take() {
                    coverage
                        .entry(aggregate_coverage_key(session_id, &tokens, rows.len()))
                        .or_default()
                        .push(rows);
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
            coverage
                .entry(aggregate_coverage_key(session_id, &tokens, rows.len()))
                .or_default()
                .push(rows);
        }
    }
    coverage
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
            .filter(|rows| messages[rows[0]].timestamp <= written_at)
            .max_by_key(|rows| messages[rows[0]].timestamp)?,
        None => available.into_iter().next()?,
    };
    for &row in rows {
        consumed[row] = true;
    }
    Some(rows.clone())
}

/// Claims the first unconsumed unified row from `candidates`.
fn claim_unified_row(candidates: Option<&Vec<usize>>, consumed: &mut [bool]) -> Option<usize> {
    let row = *candidates?.iter().find(|&&row| !consumed[row])?;
    consumed[row] = true;
    Some(row)
}

/// Claims the first unconsumed unified row from `candidates` whose token
/// breakdown and model are compatible with an agent-host single-call unit.
fn claim_compatible_unified_row(
    candidates: Option<&Vec<usize>>,
    messages: &[UnifiedMessage],
    consumed: &mut [bool],
    tokens: &TokenBreakdown,
    model_id: Option<&str>,
) -> Option<usize> {
    let row = *candidates?.iter().find(|&&row| {
        !consumed[row]
            && messages[row].tokens == *tokens
            && model_id.is_none_or(|model| models_compatible(model, &messages[row].model_id))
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

struct AgentHostUnit {
    rows: Vec<usize>,
    tokens: TokenBreakdown,
    calls: usize,
    timestamp: i64,
}

fn build_agent_host_units(messages: &[UnifiedMessage]) -> Vec<AgentHostUnit> {
    let mut units: Vec<AgentHostUnit> = Vec::new();
    let mut turn_groups: HashMap<(crate::sessions::SharedStr, String), usize> = HashMap::new();

    for (index, message) in messages
        .iter()
        .enumerate()
        .filter(|(_, message)| is_agent_host_usage_message(message))
    {
        let calls = message.message_count.max(0) as usize;
        if let Some(turn_key) = agent_host_turn_key(message) {
            let group_key = (message.session_id.clone(), turn_key.to_string());
            if let Some(&unit_idx) = turn_groups.get(&group_key) {
                let unit = &mut units[unit_idx];
                unit.rows.push(index);
                add_token_breakdown(&mut unit.tokens, &message.tokens);
                unit.calls = unit.calls.saturating_add(calls);
                unit.timestamp = unit.timestamp.max(message.timestamp);
            } else {
                let unit_idx = units.len();
                units.push(AgentHostUnit {
                    rows: vec![index],
                    tokens: message.tokens.clone(),
                    calls,
                    timestamp: message.timestamp,
                });
                turn_groups.insert(group_key, unit_idx);
            }
        } else {
            units.push(AgentHostUnit {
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

fn agent_host_unit_reported_cost(messages: &[UnifiedMessage], unit: &AgentHostUnit) -> Option<f64> {
    (!unit.rows.is_empty()
        && unit
            .rows
            .iter()
            .all(|&row| messages[row].has_authoritative_cost()))
    .then(|| unit.rows.iter().map(|&row| messages[row].cost).sum())
}

fn deduplicate_legacy_against_agent_host(
    messages: &mut [UnifiedMessage],
    ah_units: &[AgentHostUnit],
    keep: &mut [bool],
) {
    let mut ah_by_aggregate: HashMap<GrokAggregateCoverageKey, Vec<usize>> = HashMap::new();
    let mut ah_by_activity: HashMap<(crate::sessions::SharedStr, i64, i64), Vec<usize>> =
        HashMap::new();
    let mut ah_fallback_timestamps: HashMap<(crate::sessions::SharedStr, i64), usize> =
        HashMap::new();

    for (unit_idx, unit) in ah_units.iter().enumerate() {
        let session_id = &messages[unit.rows[0]].session_id;
        let agg = aggregate_coverage_key(session_id, &unit.tokens, unit.calls);
        ah_by_aggregate.entry(agg).or_default().push(unit_idx);
        if unit.rows.len() == 1 {
            ah_by_activity
                .entry((session_id.clone(), unit.timestamp, unit.tokens.total()))
                .or_default()
                .push(unit_idx);
        }
        for &row in &unit.rows {
            *ah_fallback_timestamps
                .entry((messages[row].session_id.clone(), messages[row].timestamp))
                .or_insert(0usize) += 1;
        }
    }

    let mut ah_consumed = vec![false; ah_units.len()];
    let mut transfers: Vec<(usize, f64)> = Vec::new();

    // Match structured legacy usage records and multi-call aggregates against
    // agent-host units by full token signature and call count rather than exact
    // timestamp, pairing closest timestamps first so identical signatures resolve
    // deterministically and order-invariantly.
    let mut candidate_pairs: Vec<(u64, i64, usize, usize)> = Vec::new();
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
        for &unit_idx in unit_indices {
            let unit = &ah_units[unit_idx];
            if agent_host_unit_model(messages, unit)
                .is_none_or(|model| models_compatible(model, &msg.model_id))
            {
                candidate_pairs.push((
                    unit.timestamp.abs_diff(msg.timestamp),
                    unit.timestamp,
                    unit_idx,
                    legacy_idx,
                ));
            }
        }
    }
    candidate_pairs.sort_unstable();

    for (_, _, unit_idx, legacy_idx) in candidate_pairs {
        if !keep[legacy_idx] || ah_consumed[unit_idx] {
            continue;
        }
        keep[legacy_idx] = false;
        ah_consumed[unit_idx] = true;
        if messages[legacy_idx].has_authoritative_cost() {
            transfers.push((unit_idx, messages[legacy_idx].cost));
        }
    }

    // Counter fallback rows lack a per-bucket token breakdown and keep exact
    // timestamp matching against agent-host activity.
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
            indices.iter().find(|&&unit_idx| {
                !ah_consumed[unit_idx]
                    && agent_host_unit_model(messages, &ah_units[unit_idx])
                        .is_none_or(|model| models_compatible(model, &msg.model_id))
            })
        }) {
            ah_consumed[unit_idx] = true;
            keep[legacy_idx] = false;
            if msg.has_authoritative_cost() {
                transfers.push((unit_idx, msg.cost));
            }
            continue;
        }
        if is_legacy_fallback_message(msg)
            && consume_count(
                &mut ah_fallback_timestamps,
                &(msg.session_id.clone(), msg.timestamp),
            )
        {
            keep[legacy_idx] = false;
        }
    }

    for (unit_idx, reported) in transfers {
        transfer_reported_cost(messages, &ah_units[unit_idx].rows, reported);
    }
}

/// Uses the richer, per-inference unified log for sessions it covers, and
/// deduplicates legacy `updates.jsonl` rows against agent-host `usage.json`
/// rows when both represent the same turn. Uncovered activity from every
/// source is retained so partially migrated or partially unified sessions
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
    mut messages: Vec<UnifiedMessage>,
    mut estimate: impl FnMut(&mut UnifiedMessage),
) -> Vec<UnifiedMessage> {
    let has_unified = messages.iter().any(is_unified_log_message);
    let has_agent_host = messages.iter().any(is_agent_host_usage_message);
    let has_legacy = messages
        .iter()
        .any(|message| !is_unified_log_message(message) && !is_agent_host_usage_message(message));

    if !has_unified && !(has_agent_host && has_legacy) {
        return messages;
    }

    // Group agent-host turn rows before model attribution can replace
    // `UNKNOWN_MODEL` on a row whose dedup key still ends with the original
    // model suffix.
    let ah_units = if has_agent_host {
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
    if has_agent_host && has_legacy {
        deduplicate_legacy_against_agent_host(&mut messages, &ah_units, &mut keep);
    }

    if !has_unified {
        return messages
            .into_iter()
            .zip(keep)
            .filter_map(|(message, keep)| keep.then_some(message))
            .collect();
    }

    // Exact per-row matches cover legacy single-call activity. For a legacy
    // usage record, agent-host turn, or multi-call aggregate, a complete
    // unified turn covers it only when every token bucket and the call count
    // add back to the same aggregate. Retain every unmatched row so a
    // partially unified session leaves legacy and agent-host remainders intact.
    // A unified row backs at most one non-unified turn or activity row,
    // whichever match finds it. Counter fallback rows overlap that activity by
    // design and keep their own timestamp coverage.
    let covered_turn_aggregates = unified_turn_coverage(&messages);
    let mut consumed = vec![false; messages.len()];
    let mut covered_activity: HashMap<_, Vec<usize>> = HashMap::new();
    let mut covered_fallback_timestamps = HashMap::new();
    for (index, message) in messages
        .iter()
        .enumerate()
        .filter(|(_, message)| is_unified_log_message(message))
    {
        // Legacy and agent-host rows retain their completion clock. Reconstruct
        // the unified source clock so start anchoring does not change overlap
        // selection.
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

    let ah_unit_by_first_row: HashMap<usize, usize> = ah_units
        .iter()
        .enumerate()
        .map(|(unit_idx, unit)| (unit.rows[0], unit_idx))
        .collect();

    let mut transfers = Vec::new();
    for (index, message) in messages.iter().enumerate() {
        if !keep[index] || is_unified_log_message(message) {
            continue;
        }

        if is_agent_host_usage_message(message) {
            let Some(&unit_idx) = ah_unit_by_first_row.get(&index) else {
                continue;
            };
            let unit = &ah_units[unit_idx];
            let aggregate_key =
                aggregate_coverage_key(&message.session_id, &unit.tokens, unit.calls);
            let mut covering_rows = claim_unified_turn(
                covered_turn_aggregates.get(&aggregate_key),
                &messages,
                &mut consumed,
                Some(unit.timestamp),
            );
            if covering_rows.is_none() && unit.rows.len() == 1 && unit.calls == 1 {
                let key = (
                    message.session_id.clone(),
                    unit.timestamp,
                    unit.tokens.total(),
                );
                covering_rows = claim_compatible_unified_row(
                    covered_activity.get(&key),
                    &messages,
                    &mut consumed,
                    &unit.tokens,
                    agent_host_unit_model(&messages, unit),
                )
                .map(|row| vec![row]);
            }
            if let Some(rows) = covering_rows {
                for &row in &unit.rows {
                    keep[row] = false;
                }
                if let Some(reported) = agent_host_unit_reported_cost(&messages, unit) {
                    transfers.push((rows, reported));
                }
            }
            continue;
        }

        let aggregate_key = aggregate_coverage_key(
            &message.session_id,
            &message.tokens,
            message.message_count.max(0) as usize,
        );
        // A `turn_completed` usage record and the unified log's
        // `inference_done` rows are written at different moments of the same
        // turn, so their clocks never agree exactly. Match a usage record by
        // its complete token breakdown and call count instead, for single-call
        // turns as well as multi-call ones, against a turn that started before
        // the record was written.
        let is_usage_record = is_legacy_usage_message(message);
        let mut covering_rows = if message.message_count > 1 || is_usage_record {
            claim_unified_turn(
                covered_turn_aggregates.get(&aggregate_key),
                &messages,
                &mut consumed,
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
                claim_unified_row(covered_activity.get(&key), &mut consumed).map(|row| vec![row]);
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
                transfers.push((rows, message.cost));
            }
        }
    }

    for (rows, reported) in transfers {
        transfer_reported_cost(&mut messages, &rows, reported);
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

fn agent_host_turn_key(message: &UnifiedMessage) -> Option<&str> {
    message
        .dedup_key
        .as_deref()?
        .strip_prefix(AGENT_HOST_USAGE_DEDUP_PREFIX)?
        .strip_prefix(message.session_id.as_str())?
        .strip_prefix(":turn:")?
        .strip_suffix(message.model_id.as_str())?
        .strip_suffix(':')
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

fn is_legacy_fallback_message(message: &UnifiedMessage) -> bool {
    let Some(key) = message.dedup_key.as_deref() else {
        return false;
    };
    key.starts_with("grok:")
        && !key.contains(":usage:")
        && !key.contains(":prompt:")
        && !key.ends_with(":signals")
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
        assert_eq!(gap_messages[1].timestamp, gap_messages[0].timestamp);
    }

    #[test]
    fn parse_grok_file_ignores_unrelated_usage_json() {
        let (_temp, path) = write_agent_host_fixture("unrelated", r#"{"foo":"bar"}"#, None, None);
        assert!(parse_grok_file(&path).is_empty());
    }

    #[test]
    fn prefer_unified_log_messages_deduplicates_multi_model_and_single_call_turns() {
        let (_temp_ah, usage_path) = write_agent_host_fixture(
            "session-1",
            r#"{"sessionId":"session-1","updatedAt":"2026-12-04T13:28:36Z","session":{"inputTokens":400,"outputTokens":50,"cachedReadTokens":100,"reasoningTokens":10,"totalTokens":450,"modelCalls":4,"primaryModelId":"grok-4.7"},"turns":[{"turnNumber":1,"endedAt":"2026-12-04T13:28:36Z","turnId":"t-multi","inputTokens":300,"outputTokens":40,"cachedReadTokens":100,"reasoningTokens":10,"totalTokens":340,"modelCalls":3,"primaryModelId":"grok-4.7","modelUsage":{"grok-4.7":{"inputTokens":200,"outputTokens":30,"cachedReadTokens":80,"reasoningTokens":8,"totalTokens":230,"modelCalls":2},"grok-4.5":{"inputTokens":100,"outputTokens":10,"cachedReadTokens":20,"reasoningTokens":2,"totalTokens":110,"modelCalls":1}}},{"turnNumber":2,"endedAt":"2026-12-04T13:30:00Z","turnId":"t-single","inputTokens":100,"outputTokens":10,"cachedReadTokens":0,"reasoningTokens":0,"totalTokens":110,"modelCalls":1,"primaryModelId":"grok-4.7"}]}"#,
            None,
            None,
        );
        // Legacy updates contain: (1) an aggregate duplicate of the multi-model turn,
        // (2) an exact duplicate of the single-call turn, and (3) a distinct single-call
        // turn at the same timestamp and total (110) with a different breakdown/model.
        let (_temp_legacy, updates_path) = write_fixture(
            concat!(
                r#"{"method":"session/update","params":{"sessionId":"session-1","update":{"sessionUpdate":"turn_completed","promptId":"dup-multi","usage":{"inputTokens":300,"outputTokens":40,"cachedReadTokens":100,"reasoningTokens":10,"totalTokens":340,"modelCalls":3}},"_meta":{"agentTimestampMs":1796390916000,"modelId":"grok-4.7"}}}"#,
                "\n",
                r#"{"method":"session/update","params":{"sessionId":"session-1","update":{"sessionUpdate":"turn_completed","promptId":"dup-single","usage":{"inputTokens":100,"outputTokens":10,"totalTokens":110,"modelCalls":1}},"_meta":{"agentTimestampMs":1796391000000,"modelId":"grok-4.7"}}}"#,
                "\n",
                r#"{"method":"session/update","params":{"sessionId":"session-1","update":{"sessionUpdate":"turn_completed","promptId":"distinct-same-total","usage":{"inputTokens":90,"outputTokens":20,"totalTokens":110,"modelCalls":1}},"_meta":{"agentTimestampMs":1796391000000,"modelId":"grok-4.5"}}}"#,
            ),
            None,
            None,
        );

        let ah_msgs = parse_grok_file(&usage_path);
        let mut combined = parse_grok_file(&updates_path);
        combined.extend(ah_msgs.clone());
        let without_unified = prefer_unified_log_messages(combined);

        // Both duplicates collapse; distinct legacy turn (110) + agent-host turns (340 + 110) remain.
        assert_eq!(without_unified.len(), 4);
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

        // When unified.jsonl covers the 3-call multi-model turn, both agent-host model rows
        // for that turn collapse in favor of unified.jsonl while the uncovered single-call stays.
        let (_temp_u, unified_path) = write_unified_fixture(concat!(
            r#"{"ts":"2026-12-04T13:28:34Z","pid":7,"sid":"session-1","msg":"shell.turn.inference_done","ctx":{"loop_index":1,"prompt_tokens":100,"cached_prompt_tokens":20,"completion_tokens":10,"reasoning_tokens":2}}"#,
            "\n",
            r#"{"ts":"2026-12-04T13:28:35Z","pid":7,"sid":"session-1","msg":"shell.turn.inference_done","ctx":{"loop_index":2,"prompt_tokens":100,"cached_prompt_tokens":40,"completion_tokens":15,"reasoning_tokens":4}}"#,
            "\n",
            r#"{"ts":"2026-12-04T13:28:36Z","pid":7,"sid":"session-1","msg":"shell.turn.inference_done","ctx":{"loop_index":3,"prompt_tokens":100,"cached_prompt_tokens":40,"completion_tokens":15,"reasoning_tokens":4}}"#,
        ));
        let mut with_unified_in = ah_msgs;
        with_unified_in.extend(parse_grok_file(&unified_path));
        let with_unified = prefer_unified_log_messages(with_unified_in);

        // 3 unified calls (340 tokens) + 1 uncovered agent-host turn (110 tokens) = 450 tokens, 4 calls.
        assert_eq!(with_unified.len(), 4);
        assert_eq!(
            with_unified.iter().map(|m| m.tokens.total()).sum::<i64>(),
            450
        );
        assert_eq!(with_unified.iter().map(|m| m.message_count).sum::<i32>(), 4);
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

    #[test]
    fn selector_deduplicates_three_sources_single_call_with_differing_timestamps() {
        let (_temp_ah, usage_path) = write_agent_host_fixture(
            "three-source-single",
            r#"{"sessionId":"three-source-single","updatedAt":"2026-12-04T13:00:01.250Z","session":{"inputTokens":40460,"outputTokens":1777,"cachedReadTokens":16256,"reasoningTokens":1252,"totalTokens":42237,"modelCalls":1,"primaryModelId":"grok-4.7"},"turns":[{"turnNumber":1,"endedAt":"2026-12-04T13:00:01.250Z","turnId":"t1","inputTokens":40460,"outputTokens":1777,"cachedReadTokens":16256,"reasoningTokens":1252,"totalTokens":42237,"modelCalls":1,"primaryModelId":"grok-4.7"}]}"#,
            None,
            None,
        );
        let (_temp_u, unified_path) = write_unified_fixture(
            r#"{"ts":"2026-12-04T13:00:00.000Z","pid":9,"sid":"three-source-single","msg":"shell.turn.inference_done","ctx":{"loop_index":1,"prompt_tokens":40460,"cached_prompt_tokens":16256,"completion_tokens":1777,"reasoning_tokens":1252}}"#,
        );
        // Legacy turn_completed recorded later than both unified and agent-host,
        // carrying the provider-reported cost that agent-host omits.
        let (_temp_leg_after, updates_after_path) = write_legacy_fixture_for_session(
            "three-source-single",
            r#"{"method":"session/update","params":{"sessionId":"three-source-single","update":{"sessionUpdate":"turn_completed","promptId":"p1","usage":{"inputTokens":40460,"outputTokens":1777,"cachedReadTokens":16256,"reasoningTokens":1252,"totalTokens":42237,"modelCalls":1,"costUsdTicks":1170000000}},"_meta":{"agentTimestampMs":1796389202500,"modelId":"grok-4.7"}}}"#,
        );
        // Also verify when legacy completion precedes agent-host endedAt (both after unified).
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

            let mut all_three = legacy_msgs.clone();
            all_three.extend(ah_msgs.clone());
            all_three.extend(unified_msgs.clone());
            let selected = prefer_unified_log_messages(all_three);

            assert_eq!(selected.len(), 1);
            assert!(is_unified_log_message(&selected[0]));
            assert_eq!(selected[0].model_id, "grok-4.7");
            assert_eq!(selected[0].tokens, expected_tokens);
            assert_eq!(selected[0].message_count, 1);
            assert!(selected[0].has_authoritative_cost());
            assert!((selected[0].cost - 0.117).abs() < 1e-12);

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

        let estimate_by_call = |message: &mut UnifiedMessage| {
            if is_unified_log_message(message) {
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

        // Case 1: Three sources where reported cost comes from legacy and relays through
        // agent-host onto the covering unified rows.
        let mut three_source = parse_grok_file(&updates_path);
        three_source.extend(parse_grok_file(&usage_no_cost_path));
        three_source.extend(parse_grok_file(&unified_path));
        assert_result(prefer_unified_log_messages_with_estimates(
            three_source,
            estimate_by_call,
        ));

        // Case 2: Two sources where reported cost comes directly from agent-host.
        let mut two_source = parse_grok_file(&usage_with_cost_path);
        two_source.extend(parse_grok_file(&unified_path));
        assert_result(prefer_unified_log_messages_with_estimates(
            two_source,
            estimate_by_call,
        ));
    }
}

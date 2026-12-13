//! Mistral Vibe session parser
//!
//! Mistral Vibe (Mistral AI's terminal coding agent) stores session logs under
//! `~/.vibe/logs/session/` (or `$VIBE_HOME/logs/session/`).
//!
//! Directory layout (Vibe 2.x):
//!   ~/.vibe/logs/session/session_YYYYMMDD_HHMMSS_<short_id>/
//!     ├── meta.json
//!     └── messages.jsonl
//!
//! Unified session store (current Vibe):
//!   `~/.vibe/logs/session/unified/<session-uuid>/`
//!     ├── meta.json
//!     ├── CURRENT
//!     ├── `generations/<generation>/projection-state.json`
//!     └── `journal/<sequence>.jsonl`
//!
//! Legacy Vibe 1.x flat format:
//!   ~/.vibe/logs/session/session_*.json
//!
//! Usage statistics live in one of two places. The older layouts record
//! cumulative totals in `meta.json` (or the top-level `metadata` key in legacy
//! session files) under `stats`:
//! - `session_prompt_tokens`: overall prompt tokens (includes cached prompt tokens)
//! - `session_completion_tokens`: completion / output tokens
//! - `session_cached_tokens`: cached prompt tokens
//!
//! The unified session store keeps no `stats` block in `meta.json`; each
//! billable LLM call appends a `completion_succeeded` action result to the
//! recovery journal instead, and the parser aggregates those per-call `usage`
//! records into one row per session (`read_journal_usage`). Each fold also
//! publishes the cumulative `tokenUsage` into the generation `CURRENT` names,
//! which covers calls whose journal segments were discarded.
//!
//! Cached tokens are a *subset* of the prompt tokens, not an addition to them —
//! upstream types the field that way and its own cost function subtracts the
//! cached count before charging the input rate — so the breakdown splits them
//! out instead of summing. Usage is session-granular: neither format carries a
//! per-call wall-clock timestamp alongside the usage records, so one message
//! per session is the finest row the format supports.

use super::utils::{file_modified_timestamp_ms, parse_timestamp_value};
use super::{
    normalize_workspace_key, workspace_label_from_key, BillingIdentity, BillingIdentityOrigin,
    UnifiedMessage,
};
use crate::{provider_identity, TokenBreakdown};
use serde_json::Value;
use std::path::{Path, PathBuf};

/// Alias of the model Vibe resolves an unpinned session to when the session
/// snapshot does not carry a `config.models` table to read it from. Upstream's
/// own default (`DEFAULT_ACTIVE_MODEL_CONFIG` in `vibe/core/config/vibe_schema.py`)
/// publishes this alias; `name` on the same record is the CLI-routed wire id
/// (`mistral-vibe-cli-latest`), which no pricing dataset carries.
const DEFAULT_MODEL_ALIAS: &str = "mistral-medium-latest";

/// Resolve the session's model from a Vibe metadata record.
///
/// `config.active_model` is the pinned alias, but it is **empty by default**:
/// upstream documents `""` as `UNPINNED_ACTIVE_MODEL`, the sentinel for "follow
/// the configured default" rather than missing data, and a session stays
/// unpinned until the user runs `/model`. A blank value therefore has to fall
/// through instead of being accepted as a model id — an empty `model_id` leaves
/// the Model column blank and, because no pricing row can match it, prices the
/// whole session at zero.
///
/// Resolution order mirrors upstream's `get_active_model`: the pinned alias,
/// then the session's own `config.models` table (single-entry for a default
/// install), then the published default alias.
fn resolve_model(meta: &Value) -> String {
    let pinned = meta
        .pointer("/config/active_model")
        .and_then(Value::as_str)
        .or_else(|| meta.get("active_model").and_then(Value::as_str))
        .or_else(|| meta.get("model").and_then(Value::as_str))
        .map(str::trim)
        .filter(|model| !model.is_empty());
    if let Some(model) = pinned {
        return model.to_string();
    }

    // An unpinned session still names the models it was configured with. Prefer
    // the record's own `alias` over its map key: both identify the same model,
    // but the alias is what the CLI displays and what upstream pins on `/model`.
    if let Some(models) = meta.pointer("/config/models").and_then(Value::as_object) {
        let mut aliases: Vec<&str> = models
            .iter()
            .map(|(key, entry)| {
                entry
                    .get("alias")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|alias| !alias.is_empty())
                    .unwrap_or(key.as_str())
            })
            .filter(|alias| !alias.is_empty())
            .collect();
        if aliases.len() == 1 {
            return aliases[0].to_string();
        }
        // More than one configured model and nothing pinned: the transcript
        // cannot say which one ran, so pick deterministically rather than
        // letting map iteration order decide.
        if aliases.len() > 1 {
            aliases.sort_unstable();
            if let Some(default) = aliases
                .iter()
                .find(|alias| **alias == DEFAULT_MODEL_ALIAS)
                .or_else(|| aliases.first())
            {
                return (*default).to_string();
            }
        }
    }

    DEFAULT_MODEL_ALIAS.to_string()
}

/// Provider the session's config snapshot assigns to `model`.
///
/// `meta.json` records the config the session ran with. Its `models` table
/// names each model's `provider`; older snapshots dump it as a list of
/// records, newer ones as a map keyed by alias.
fn configured_provider<'a>(meta: &'a Value, model: &str) -> Option<&'a str> {
    let models = meta.pointer("/config/models")?;
    let alias_of = |key: Option<&'a str>, entry: &'a Value| {
        entry
            .get("alias")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|alias| !alias.is_empty())
            .or(key)
    };
    let entry = match models {
        Value::Object(map) => map
            .iter()
            .find(|(key, entry)| alias_of(Some(key.as_str()), entry) == Some(model))
            .map(|(_, entry)| entry),
        Value::Array(list) => list
            .iter()
            .find(|entry| alias_of(None, entry) == Some(model)),
        _ => None,
    }?;
    entry
        .get("provider")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|provider| !provider.is_empty())
}

/// Aggregate usage from a unified-session-store recovery journal.
///
/// Every billable LLM call appends one `action_result` event to
/// `journal/<sequence>.jsonl` whose payload is a `completion_succeeded`
/// result carrying a `usage` object:
///
/// ```json
/// {
///   "type": "action_result",
///   "payload": {
///     "result": {
///       "type": "completion_succeeded",
///       "result": { "usage": { "input_tokens": 25491, ... } }
///     }
///   }
/// }
/// ```
///
/// `usage` follows the same subset convention as the legacy `stats` fields:
/// `cached_input_tokens` and `cache_write_tokens` are counted inside
/// `input_tokens`, and `reasoning_tokens` inside `output_tokens`, so the sums
/// are split out into their own breakdown buckets here rather than
/// double-counted.
///
/// The journal is a *recovery* log, not an archive: on every generation
/// rollover Vibe deletes the segments older generations needed, so calls
/// whose segments already rotated away are no longer enumerable. Their usage
/// survives in the cumulative `tokenUsage` snapshot that `set_envelope`
/// deltas carry (`payload.delta[].state.session.tokenUsage` — not to be
/// confused with `contextUsage`, which is the current context composition,
/// not billing data). The same snapshot is folded into the projection state
/// of the generation `CURRENT` names, which seeds the envelope: a fold can
/// discard every segment that carried a `set_envelope` while the retained ones
/// hold only records without one. The snapshot and the retained per-call
/// records cover different windows, so each bucket takes the larger of the
/// two: the envelope recovers rotated-away history, while fresh calls appended
/// between envelope updates are only in the per-call sums.
///
/// Line-level failures are skipped rather than treated as fatal: the journal of
/// a live session ends in a partially written line, and segments are rewritten
/// during recovery. A session directory with neither a `journal/` nor a
/// `CURRENT` generation (older layouts without `stats`, or a foreign
/// `meta.json`) reads as zero usage.
fn read_journal_usage(session_dir: &Path) -> (TokenBreakdown, i64) {
    let mut tokens = TokenBreakdown::default();
    let mut llm_calls: i64 = 0;
    // Latest cumulative snapshot: (inputTokens, outputTokens, cachedInputTokens).
    // The journal only records what happened after the current generation, so
    // the generation's folded snapshot seeds it and any envelope the retained
    // segments carry replaces it as newer.
    let mut envelope: Option<(i64, i64, i64)> = vibe_generation_projection_path(session_dir)
        .and_then(|path| std::fs::read_to_string(path).ok())
        .and_then(|content| serde_json::from_str::<Value>(&content).ok())
        .and_then(|state| {
            state
                .pointer("/snapshot/session/tokenUsage")
                .and_then(token_usage_snapshot)
        });

    let mut files: Vec<PathBuf> = std::fs::read_dir(session_dir.join("journal"))
        .map(|entries| {
            entries
                .filter_map(Result::ok)
                .map(|entry| entry.path())
                .filter(|path| path.extension().and_then(|ext| ext.to_str()) == Some("jsonl"))
                .collect()
        })
        .unwrap_or_default();
    files.sort();

    for file in files {
        let Ok(content) = std::fs::read_to_string(&file) else {
            continue;
        };
        for line in content.lines() {
            let Ok(event) = serde_json::from_str::<Value>(line) else {
                continue;
            };
            match event.get("type").and_then(Value::as_str) {
                Some("action_result") => {}
                Some("projection_delta") => {
                    let Some(delta) = event.pointer("/payload/delta").and_then(Value::as_array)
                    else {
                        continue;
                    };
                    for op in delta {
                        if op.get("op").and_then(Value::as_str) != Some("set_envelope") {
                            continue;
                        }
                        if let Some(usage) = op
                            .pointer("/state/session/tokenUsage")
                            .and_then(token_usage_snapshot)
                        {
                            envelope = Some(usage);
                        }
                    }
                    continue;
                }
                _ => continue,
            }
            if event
                .pointer("/payload/result/type")
                .and_then(Value::as_str)
                != Some("completion_succeeded")
            {
                continue;
            }
            let Some(usage) = event
                .pointer("/payload/result/result/usage")
                .filter(|value| value.is_object())
            else {
                continue;
            };

            tokens.input = tokens.input.saturating_add(
                usage
                    .get("input_tokens")
                    .and_then(Value::as_i64)
                    .unwrap_or(0),
            );
            tokens.output = tokens.output.saturating_add(
                usage
                    .get("output_tokens")
                    .and_then(Value::as_i64)
                    .unwrap_or(0),
            );
            tokens.cache_read = tokens.cache_read.saturating_add(
                usage
                    .get("cached_input_tokens")
                    .and_then(Value::as_i64)
                    .unwrap_or(0),
            );
            tokens.cache_write = tokens.cache_write.saturating_add(
                usage
                    .get("cache_write_tokens")
                    .and_then(Value::as_i64)
                    .unwrap_or(0),
            );
            tokens.reasoning = tokens.reasoning.saturating_add(
                usage
                    .get("reasoning_tokens")
                    .and_then(Value::as_i64)
                    .unwrap_or(0),
            );
            llm_calls = llm_calls.saturating_add(1);
        }
    }

    // Reconcile the two bases before splitting the subsets out. The envelope
    // has no cache-write or reasoning split, so those buckets keep their
    // per-call sums.
    let raw_input = tokens.input;
    let raw_output = tokens.output;
    if let Some((env_input, env_output, env_cached)) = envelope {
        tokens.input = raw_input.max(env_input);
        tokens.output = raw_output.max(env_output);
        tokens.cache_read = tokens.cache_read.max(env_cached);
    }

    // Split the subset buckets out of the summed totals so `total()` matches
    // the sources' own `total_tokens` sums: cached and cache-written prompt
    // tokens are part of `input_tokens`, reasoning part of `output_tokens`.
    tokens.input = tokens
        .input
        .saturating_sub(tokens.cache_read)
        .saturating_sub(tokens.cache_write)
        .max(0);
    // The envelope's `outputTokens` already counts reasoning, and it carries
    // no split, so when the envelope's figure wins the journal's reasoning
    // bucket must not be added on top of it.
    if tokens.output == raw_output {
        tokens.output = tokens.output.saturating_sub(tokens.reasoning).max(0);
    } else {
        tokens.reasoning = 0;
    }

    (tokens, llm_calls)
}

/// `(inputTokens, outputTokens, cachedInputTokens)` of a camelCase
/// `tokenUsage` snapshot.
fn token_usage_snapshot(usage: &Value) -> Option<(i64, i64, i64)> {
    usage.is_object().then(|| {
        let field = |name| usage.get(name).and_then(Value::as_i64).unwrap_or(0);
        (
            field("inputTokens"),
            field("outputTokens"),
            field("cachedInputTokens"),
        )
    })
}

/// `generations/<generation>/projection-state.json` of the generation the
/// session's `CURRENT` pointer names. Every fold publishes the cumulative
/// `tokenUsage` there before it discards superseded journal segments, so it
/// holds usage the retained segments may no longer carry.
fn vibe_generation_projection_path(session_dir: &Path) -> Option<PathBuf> {
    let current = std::fs::read_to_string(session_dir.join("CURRENT")).ok()?;
    let current = serde_json::from_str::<Value>(&current).ok()?;
    let generation = current.get("generation").and_then(Value::as_str)?;
    if generation.is_empty() || !generation.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    Some(
        session_dir
            .join("generations")
            .join(generation)
            .join("projection-state.json"),
    )
}

/// Files a unified-layout `meta.json` parse reads besides `meta.json`
/// itself, as `(name, path)` pairs for the source cache's related-file
/// fingerprints: the retained journal segments, plus `CURRENT` and the
/// projection state of the generation it names. Journal appends, rotation, and
/// folds change usage without touching `meta.json`, so all of them have to
/// participate in cache invalidation.
pub(crate) fn vibe_journal_paths(meta_path: &Path) -> Vec<(String, PathBuf)> {
    let Some(session_dir) = meta_path.parent() else {
        return Vec::new();
    };
    let mut paths: Vec<(String, PathBuf)> = std::fs::read_dir(session_dir.join("journal"))
        .map(|entries| {
            entries
                .filter_map(Result::ok)
                .map(|entry| entry.path())
                .filter(|path| path.extension().and_then(|ext| ext.to_str()) == Some("jsonl"))
                .filter_map(|path| {
                    let name = path.file_name()?.to_str()?.to_string();
                    Some((name, path))
                })
                .collect()
        })
        .unwrap_or_default();
    let current = session_dir.join("CURRENT");
    if current.is_file() {
        if let Some(projection) = vibe_generation_projection_path(session_dir) {
            paths.push(("projection-state.json".to_string(), projection));
        }
        paths.push(("CURRENT".to_string(), current));
    }
    paths.sort();
    paths
}

pub fn parse_vibe_file(path: &Path) -> Vec<UnifiedMessage> {
    let Ok(content) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    if content.trim().is_empty() {
        return Vec::new();
    }
    let Ok(root) = serde_json::from_str::<Value>(&content) else {
        return Vec::new();
    };

    // Vibe 1.x flat files wrap metadata under a "metadata" key;
    // Vibe 2.x meta.json has metadata at the root.
    let meta = if let Some(sub_meta) = root.get("metadata").filter(|v| v.is_object()) {
        sub_meta
    } else {
        &root
    };

    // Usage comes from one of two shapes: the cumulative `stats` block that
    // `session_*/meta.json` and legacy flat files carry, or — when `meta.json`
    // has no `stats` — the session's recovery journal in the sibling `journal/`
    // directory (unified session store).
    let (tokens, message_count) = match meta.get("stats").filter(|v| v.is_object()) {
        Some(stats) => {
            let prompt_tokens = stats
                .get("session_prompt_tokens")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let completion_tokens = stats
                .get("session_completion_tokens")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let cached_tokens = stats
                .get("session_cached_tokens")
                .and_then(Value::as_i64)
                .unwrap_or(0);

            let tokens = TokenBreakdown {
                input: prompt_tokens.saturating_sub(cached_tokens).max(0),
                output: completion_tokens.max(0),
                cache_read: cached_tokens.max(0),
                ..Default::default()
            };

            let count = stats
                .get("steps")
                .and_then(Value::as_i64)
                .filter(|&steps| steps > 0)
                .or_else(|| {
                    meta.get("total_messages")
                        .and_then(Value::as_i64)
                        .filter(|&total| total > 0)
                });

            (tokens, count)
        }
        None => {
            let session_dir = path.parent().unwrap_or(path);
            let (tokens, llm_calls) = read_journal_usage(session_dir);
            (tokens, Some(llm_calls))
        }
    };

    if tokens.total() == 0 {
        return Vec::new();
    }

    // Date the session-granular row by `start_time`, falling back to
    // `end_time`. `end_time` moves forward every time an old session is
    // resumed — even a resume whose turn fails before any billable call —
    // which relocates the session's entire cumulative usage (envelope
    // included) to the resume day and rewrites historical daily totals
    // retroactively. `start_time` is stable, and for the common single-day
    // session both fall on the same day anyway.
    let timestamp = meta
        .get("start_time")
        .and_then(parse_timestamp_value)
        .or_else(|| meta.get("end_time").and_then(parse_timestamp_value))
        .filter(|&ts| ts > 0)
        .unwrap_or_else(|| file_modified_timestamp_ms(path));

    let session_id = meta
        .get("session_id")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(String::from)
        .unwrap_or_else(|| {
            if path.file_name().and_then(|f| f.to_str()) == Some("meta.json") {
                path.parent()
                    .and_then(|p| p.file_name())
                    .and_then(|f| f.to_str())
                    .unwrap_or("unknown")
                    .to_string()
            } else {
                path.file_stem()
                    .and_then(|f| f.to_str())
                    .unwrap_or("unknown")
                    .to_string()
            }
        });

    let model = resolve_model(meta);
    let model = model.as_str();
    // Vibe defaults to Mistral's own hosted channel: the built-in catalog is
    // Mistral models plus "Mistral Hosted" partner models (GLM, DeepSeek, ...),
    // so usage is served and billed through Mistral even when the model name
    // carries another publisher's family — the same `KnownHostedChannel`
    // treatment Cursor and Zed sessions get. A model the user configured on
    // another provider (OpenAI, a local llama.cpp server, ...) is served there
    // instead, so the session's own provider record wins over the default.
    let other_provider = configured_provider(meta, model)
        .filter(|provider| !provider.eq_ignore_ascii_case("mistral"));
    let provider = match other_provider {
        Some(raw) => provider_identity::canonical_provider(raw).unwrap_or_else(|| raw.to_string()),
        None => "mistralai".to_string(),
    };

    let dedup_key = format!("vibe:{session_id}");

    let mut message = UnifiedMessage::new_with_dedup(
        "vibe",
        model,
        &provider,
        session_id,
        timestamp,
        tokens,
        0.0,
        Some(dedup_key),
    );

    if other_provider.is_none() {
        message.billing_identity = BillingIdentity::from_explicit(
            Some("mistral"),
            BillingIdentityOrigin::KnownHostedChannel,
        );
    }

    let origin_dir = meta
        .get("origin_directory")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|d| !d.is_empty())
        .or_else(|| {
            meta.pointer("/environment/working_directory")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|d| !d.is_empty())
        });

    if let Some(dir) = origin_dir {
        let workspace_key = normalize_workspace_key(dir);
        let workspace_label = workspace_key.as_deref().and_then(workspace_label_from_key);
        if workspace_key.is_some() {
            message.set_workspace(workspace_key, workspace_label);
        }
    }

    if let Some(title) = meta.get("title").and_then(Value::as_str) {
        let trimmed = title.trim();
        if !trimmed.is_empty() {
            message.session_title = Some(trimmed.into());
        }
    }

    if let Some(count) = message_count.filter(|&count| count > 0) {
        message.message_count = count.min(i32::MAX as i64) as i32;
    }

    vec![message]
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn test_parse_vibe_v2_metadata() {
        let dir = tempdir().unwrap();
        let session_dir = dir.path().join("session_20261010_080000_abc123");
        std::fs::create_dir_all(&session_dir).unwrap();
        let meta_file = session_dir.join("meta.json");

        let json = r#"{
            "session_id": "019e1e27-6f8e-73cb-b0eb-78da684e5111",
            "start_time": "2026-10-10T08:00:00Z",
            "end_time": "2026-10-10T08:05:00Z",
            "title": "Refactor parser",
            "origin_directory": "/home/ubuntu/repo",
            "environment": {
                "working_directory": "/home/ubuntu/repo"
            },
            "config": {
                "active_model": "codestral-latest"
            },
            "stats": {
                "steps": 3,
                "session_prompt_tokens": 15000,
                "session_completion_tokens": 1200,
                "session_cached_tokens": 5000
            }
        }"#;
        std::fs::write(&meta_file, json).unwrap();

        let msgs = parse_vibe_file(&meta_file);
        assert_eq!(msgs.len(), 1);
        let msg = &msgs[0];
        assert_eq!(msg.client, "vibe");
        assert_eq!(msg.session_id, "019e1e27-6f8e-73cb-b0eb-78da684e5111");
        assert_eq!(msg.model_id, "codestral-latest");
        assert_eq!(msg.provider_id, "mistralai");
        assert_eq!(msg.tokens.input, 10000); // 15000 - 5000
        assert_eq!(msg.tokens.output, 1200);
        assert_eq!(msg.tokens.cache_read, 5000);
        assert_eq!(msg.message_count, 3);
        assert_eq!(msg.session_title.as_deref(), Some("Refactor parser"));
        assert_eq!(msg.workspace_key.as_deref(), Some("/home/ubuntu/repo"));
    }

    #[test]
    fn test_parse_vibe_v1_legacy_format() {
        let dir = tempdir().unwrap();
        let session_file = dir.path().join("session_20260901_010203.json");

        let json = r#"{
            "metadata": {
                "session_id": "legacy-session-1",
                "start_time": "2026-09-01T01:02:03Z",
                "active_model": "mistral-large-latest",
                "stats": {
                    "steps": 1,
                    "session_prompt_tokens": 8000,
                    "session_completion_tokens": 500,
                    "session_cached_tokens": 0
                }
            },
            "messages": []
        }"#;
        std::fs::write(&session_file, json).unwrap();

        let msgs = parse_vibe_file(&session_file);
        assert_eq!(msgs.len(), 1);
        let msg = &msgs[0];
        assert_eq!(msg.client, "vibe");
        assert_eq!(msg.session_id, "legacy-session-1");
        assert_eq!(msg.model_id, "mistral-large-latest");
        assert_eq!(msg.tokens.input, 8000);
        assert_eq!(msg.tokens.output, 500);
        assert_eq!(msg.tokens.cache_read, 0);
    }

    #[test]
    fn test_parse_vibe_skips_zero_usage() {
        let dir = tempdir().unwrap();
        let meta_file = dir.path().join("meta.json");

        let json = r#"{
            "session_id": "zero-session",
            "stats": {
                "session_prompt_tokens": 0,
                "session_completion_tokens": 0,
                "session_cached_tokens": 0
            }
        }"#;
        std::fs::write(&meta_file, json).unwrap();

        let msgs = parse_vibe_file(&meta_file);
        assert!(msgs.is_empty());
    }

    #[test]
    fn test_parse_vibe_uses_configured_provider_of_active_model() {
        let dir = tempdir().unwrap();

        // Older `meta.json` files dump the whole config, where `models` is a
        // list of `{name, provider, alias}` records.
        let legacy_file = dir.path().join("session_legacy-gpt/meta.json");
        std::fs::create_dir_all(legacy_file.parent().unwrap()).unwrap();
        std::fs::write(
            &legacy_file,
            r#"{
                "session_id": "legacy-gpt",
                "start_time": "2026-10-01T10:00:00+00:00",
                "config": {
                    "active_model": "gpt-5",
                    "providers": [
                        {"name": "mistral", "api_base": "https://api.mistral.ai/v1"},
                        {"name": "openai", "api_base": "https://api.openai.com/v1"}
                    ],
                    "models": [
                        {"name": "mistral-vibe-cli-latest", "provider": "mistral", "alias": "devstral-2"},
                        {"name": "gpt-5", "provider": "openai", "alias": "gpt-5"}
                    ]
                },
                "stats": {
                    "session_prompt_tokens": 100000,
                    "session_completion_tokens": 5000,
                    "session_cached_tokens": 40000,
                    "steps": 4
                }
            }"#,
        )
        .unwrap();

        let msgs = parse_vibe_file(&legacy_file);
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].model_id, "gpt-5");
        assert_eq!(msgs[0].provider_id, "openai");
        // Mistral does not serve or bill this session, and the session does
        // not record another billing channel.
        assert_eq!(msgs[0].billing_identity, BillingIdentity::Unknown);

        // Current `meta.json` snapshots key `models` by alias. A user-defined
        // provider is reported under its own name.
        let meta_file = write_unified_session(
            dir.path(),
            r#"{
                "session_id": "local-qwen",
                "config": {
                    "active_model": "qwen-local",
                    "models": {
                        "mistral-medium-3.5": {"name": "mistral-vibe-cli-latest", "provider": "mistral", "alias": "mistral-medium-3.5"},
                        "qwen-local": {"name": "qwen3-coder", "provider": "llamacpp", "alias": "qwen-local"}
                    }
                },
                "stats": {"session_prompt_tokens": 2000, "session_completion_tokens": 100}
            }"#,
            &[],
        );
        let msgs = parse_vibe_file(&meta_file);
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].provider_id, "llamacpp");
        assert_eq!(msgs[0].billing_identity, BillingIdentity::Unknown);
    }

    #[test]
    fn test_parse_vibe_mistral_provider_keeps_hosted_billing_channel() {
        let dir = tempdir().unwrap();

        // A model served through the `mistral` provider stays on Mistral's
        // hosted channel, even when its name carries another family.
        let meta_file = write_unified_session(
            dir.path(),
            r#"{
                "session_id": "hosted-glm",
                "config": {
                    "active_model": "zai-glm-5-3",
                    "models": {
                        "zai-glm-5-3": {"name": "zai-glm-5-3", "provider": "mistral", "alias": "zai-glm-5-3"}
                    }
                },
                "stats": {"session_prompt_tokens": 2000, "session_completion_tokens": 100}
            }"#,
            &[],
        );
        let msgs = parse_vibe_file(&meta_file);
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].provider_id, "mistralai");
        assert_eq!(msgs[0].billing_identity.id(), Some("mistral"));
    }

    fn write_unified_session(dir: &Path, meta_json: &str, journal: &[(&str, &str)]) -> PathBuf {
        let session_dir = dir
            .join("unified")
            .join("02319c03-8ba2-c2ba-9b18-713e5bde0ddd");
        std::fs::create_dir_all(session_dir.join("journal")).unwrap();
        let meta_file = session_dir.join("meta.json");
        std::fs::write(&meta_file, meta_json).unwrap();
        for (name, content) in journal {
            std::fs::write(session_dir.join("journal").join(name), content).unwrap();
        }
        meta_file
    }

    #[test]
    fn test_parse_vibe_unified_journal_aggregates_usage() {
        let dir = tempdir().unwrap();

        let meta_json = r#"{
            "session_id": "02319c03-8ba2-c2ba-9b18-713e5bde0ddd",
            "start_time": "2026-11-29T18:30:22.205000+00:00",
            "end_time": "2026-11-29T18:36:34.674000+00:00",
            "title": "Tokscale upstream sync",
            "origin_directory": "/home/ataide/developer/OSS/tokscale",
            "config": {
                "active_model": "zai-glm-5-3",
                "model_name": "zai-glm-5-3"
            }
        }"#;

        // Noise the journal also contains: the `contextUsage` envelope is a
        // context snapshot (not billing data), failed completions carry no
        // usage, and the trailing line of a live journal is torn.
        let journal_one = concat!(
            // `contextUsage` is the current context composition, not billing
            // data, and must stay ignored. The `tokenUsage` snapshot is a
            // stale cumulative figure that the retained calls already exceed,
            // so the per-call sums win every bucket.
            "{\"type\":\"projection_delta\",\"payload\":{\"delta\":[{\"op\":\"set_envelope\",\"state\":{\"session\":{\"contextUsage\":{\"inputTokens\":999999,\"outputTokens\":999999,\"cachedInputTokens\":0,\"totalTokens\":1999998},\"tokenUsage\":{\"inputTokens\":5000,\"outputTokens\":100,\"cachedInputTokens\":4000,\"totalTokens\":5100}}}}]}}\n",
            "{\"type\":\"action_result\",\"payload\":{\"action_id\":\"a1\",\"result\":{\"action_id\":\"a1\",\"type\":\"completion_succeeded\",\"result\":{\"finish_reason\":\"tool_call\",\"usage\":{\"input_tokens\":30000,\"output_tokens\":1200,\"cached_input_tokens\":25000,\"cache_write_tokens\":500,\"reasoning_tokens\":300,\"total_tokens\":31200}}}}}\n",
            "{\"type\":\"action_result\",\"payload\":{\"result\":{\"type\":\"completion_failed\",\"result\":{\"error\":\"boom\"}}}}\n",
            "  {\"type\": \"action_result\"\n",
        );
        let journal_two = "{\"type\":\"action_result\",\"payload\":{\"action_id\":\"a2\",\"result\":{\"action_id\":\"a2\",\"type\":\"completion_succeeded\",\"result\":{\"finish_reason\":\"stop\",\"usage\":{\"input_tokens\":10000,\"output_tokens\":800,\"cached_input_tokens\":8000,\"cache_write_tokens\":0,\"reasoning_tokens\":200,\"total_tokens\":10800}}}}}\n";

        let meta_file = write_unified_session(
            dir.path(),
            meta_json,
            &[
                ("0000000000000005.jsonl", journal_one),
                ("0000000000000006.jsonl", journal_two),
            ],
        );

        let msgs = parse_vibe_file(&meta_file);
        assert_eq!(msgs.len(), 1);
        let msg = &msgs[0];
        assert_eq!(msg.client, "vibe");
        assert_eq!(msg.session_id, "02319c03-8ba2-c2ba-9b18-713e5bde0ddd");
        assert_eq!(msg.model_id, "zai-glm-5-3");
        // Vibe bills through Mistral even for partner models whose name
        // carries another publisher's family.
        assert_eq!(msg.provider_id, "mistralai");
        assert_eq!(msg.billing_identity.id(), Some("mistral"));
        assert!(matches!(
            msg.billing_identity,
            BillingIdentity::Known {
                origin: BillingIdentityOrigin::KnownHostedChannel,
                ..
            }
        ));
        // 40000 raw input - 33000 cached - 500 cache-written
        assert_eq!(msg.tokens.input, 6500);
        // 2000 raw output - 500 reasoning
        assert_eq!(msg.tokens.output, 1500);
        assert_eq!(msg.tokens.cache_read, 33000);
        assert_eq!(msg.tokens.cache_write, 500);
        assert_eq!(msg.tokens.reasoning, 500);
        // Buckets sum back to the journal's own totals: 31200 + 10800.
        assert_eq!(msg.tokens.total(), 42000);
        assert_eq!(msg.message_count, 2);
        assert_eq!(msg.session_title.as_deref(), Some("Tokscale upstream sync"));
        assert_eq!(
            msg.workspace_key.as_deref(),
            Some("/home/ataide/developer/OSS/tokscale")
        );
        assert!(msg.timestamp > 0);
    }

    #[test]
    fn test_parse_vibe_unified_envelope_recovers_rotated_journal_usage() {
        let dir = tempdir().unwrap();

        let meta_json = r#"{
            "session_id": "02319c03-8ba2-c2ba-9b18-713e5bde0ddd",
            "start_time": "2026-11-29T18:30:22.205000+00:00",
            "end_time": "2026-11-29T19:15:00.000000+00:00",
            "config": {
                "active_model": "zai-glm-5-3"
            }
        }"#;

        // A post-rotation journal: only the two most recent calls are still
        // enumerable, while the cumulative `tokenUsage` envelope carries the
        // whole session, including the calls whose segments rotated away.
        let journal = concat!(
            "{\"type\":\"projection_delta\",\"payload\":{\"delta\":[{\"op\":\"set_envelope\",\"state\":{\"session\":{\"tokenUsage\":{\"inputTokens\":1000000,\"outputTokens\":50000,\"cachedInputTokens\":900000,\"totalTokens\":1050000}}}}]}}\n",
            "{\"type\":\"action_result\",\"payload\":{\"result\":{\"type\":\"completion_succeeded\",\"result\":{\"usage\":{\"input_tokens\":30000,\"output_tokens\":1200,\"cached_input_tokens\":25000,\"cache_write_tokens\":500,\"reasoning_tokens\":300,\"total_tokens\":31200}}}}}\n",
            "{\"type\":\"action_result\",\"payload\":{\"result\":{\"type\":\"completion_succeeded\",\"result\":{\"usage\":{\"input_tokens\":10000,\"output_tokens\":800,\"cached_input_tokens\":8000,\"cache_write_tokens\":0,\"reasoning_tokens\":200,\"total_tokens\":10800}}}}}\n",
        );

        let meta_file = write_unified_session(
            dir.path(),
            meta_json,
            &[("0000000000002125.jsonl", journal)],
        );

        let msgs = parse_vibe_file(&meta_file);
        assert_eq!(msgs.len(), 1);
        let msg = &msgs[0];
        // The envelope wins every bucket it covers: 1000000 raw input -
        // 900000 cached - 500 cache-written.
        assert_eq!(msg.tokens.input, 99500);
        // The envelope's output figure carries no reasoning split, so the
        // journal's reasoning bucket must not be added on top of it.
        assert_eq!(msg.tokens.output, 50000);
        assert_eq!(msg.tokens.cache_read, 900000);
        assert_eq!(msg.tokens.cache_write, 500);
        assert_eq!(msg.tokens.reasoning, 0);
        // Buckets sum back to the envelope's own total.
        assert_eq!(msg.tokens.total(), 1050000);
        // Call counts stay journal-based: the envelope carries no count.
        assert_eq!(msg.message_count, 2);
    }

    #[test]
    fn test_parse_vibe_unified_seeds_envelope_from_current_generation() {
        let dir = tempdir().unwrap();

        let meta_json = r#"{
            "session_id": "sess-after-refold",
            "start_time": "2026-11-29T18:30:22+00:00",
            "end_time": "2026-11-29T19:00:00+00:00",
            "config": {"active_model": "mistral-medium-3.5"}
        }"#;

        // A later fold rotated away every segment that carried a
        // `set_envelope`: the retained segments hold only an empty
        // facts-only projection delta and a fresh empty segment. The folded
        // cumulative usage survives only in the generation `CURRENT` names.
        let meta_file = write_unified_session(
            dir.path(),
            meta_json,
            &[
                (
                    "0000000000000008.jsonl",
                    "{\"type\":\"projection_delta\",\"sequence\":8,\"payload\":{\"delta\":[],\"watermark\":9,\"session_api\":{}}}\n",
                ),
                ("0000000000000009.jsonl", ""),
            ],
        );
        let session_dir = meta_file.parent().unwrap();
        std::fs::write(
            session_dir.join("CURRENT"),
            r#"{"generation":"0000000000000007","snapshot_sequence":7}"#,
        )
        .unwrap();
        let generation_dir = session_dir.join("generations/0000000000000007");
        std::fs::create_dir_all(&generation_dir).unwrap();
        std::fs::write(
            generation_dir.join("projection-state.json"),
            r#"{"projection_state_version":1,"session_id":"sess-after-refold","snapshot_sequence":7,"watermark":9,"snapshot":{"session":{"id":"sess-after-refold","tokenUsage":{"inputTokens":500000,"outputTokens":20000,"cachedInputTokens":400000,"totalTokens":520000}}}}"#,
        )
        .unwrap();
        // A superseded generation must not be read: `CURRENT` decides.
        let stale_dir = session_dir.join("generations/0000000000000005");
        std::fs::create_dir_all(&stale_dir).unwrap();
        std::fs::write(
            stale_dir.join("projection-state.json"),
            r#"{"snapshot":{"session":{"tokenUsage":{"inputTokens":9000000,"outputTokens":9000000,"cachedInputTokens":0,"totalTokens":18000000}}}}"#,
        )
        .unwrap();

        let msgs = parse_vibe_file(&meta_file);
        assert_eq!(msgs.len(), 1);
        let msg = &msgs[0];
        assert_eq!(msg.session_id, "sess-after-refold");
        // 500000 raw input - 400000 cached
        assert_eq!(msg.tokens.input, 100000);
        assert_eq!(msg.tokens.output, 20000);
        assert_eq!(msg.tokens.cache_read, 400000);
        assert_eq!(msg.tokens.total(), 520000);
    }

    #[test]
    fn test_parse_vibe_unified_dates_multi_day_session_by_start_time() {
        let dir = tempdir().unwrap();

        // A session that ran Dec 5 and was resumed Dec 10 (the resume turn
        // failed, so it added no usage). The journal retains only the
        // cumulative envelope from the resume, whose `updatedAt` is Dec 10.
        // The row must stay dated by the session's `start_time`: dating it by
        // `end_time` would relocate the whole session onto the resume day and
        // rewrite every earlier daily total retroactively.
        let meta_json = r#"{
            "session_id": "resumed-multiday-session",
            "start_time": "2026-12-05T12:04:19.087000+00:00",
            "end_time": "2026-12-10T04:31:42.636000+00:00",
            "config": {"active_model": "mistral-large-4-0"}
        }"#;
        let journal = concat!(
            "{\"type\":\"projection_delta\",\"payload\":{\"delta\":[{\"op\":\"set_envelope\",\"state\":{\"session\":{\"tokenUsage\":{\"inputTokens\":1000000,\"outputTokens\":5000,\"cachedInputTokens\":900000,\"totalTokens\":1005000},\"updatedAt\":1796877102636}}}]}}\n",
        );

        let meta_file = write_unified_session(
            dir.path(),
            meta_json,
            &[("0000000000008307.jsonl", journal)],
        );

        let msgs = parse_vibe_file(&meta_file);
        assert_eq!(msgs.len(), 1);
        let msg = &msgs[0];
        assert_eq!(msg.session_id, "resumed-multiday-session");
        assert_eq!(msg.tokens.input, 100000);
        assert_eq!(msg.tokens.output, 5000);
        assert_eq!(msg.tokens.cache_read, 900000);
        // `start_time` (Dec 5), not `end_time` / envelope `updatedAt` (Dec 10).
        assert_eq!(msg.timestamp, 1796472259087);
    }

    #[test]
    fn test_parse_vibe_unified_without_journal_or_usage_is_skipped() {
        let dir = tempdir().unwrap();

        // No `stats` and no `journal/` sibling: nothing to price.
        let meta_file = write_unified_session(
            dir.path(),
            r#"{"session_id": "no-journal", "config": {"active_model": "codestral-latest"}}"#,
            &[],
        );
        assert!(parse_vibe_file(&meta_file).is_empty());

        // A journal whose completions all report zero usage is skipped too,
        // matching the `stats`-format behavior.
        let zero_journal = "{\"type\":\"action_result\",\"payload\":{\"result\":{\"type\":\"completion_succeeded\",\"result\":{\"usage\":{\"input_tokens\":0,\"output_tokens\":0,\"cached_input_tokens\":0}}}}}\n";
        let meta_file = write_unified_session(
            dir.path(),
            r#"{"session_id": "zero-journal", "config": {"active_model": "codestral-latest"}}"#,
            &[("0000000000000001.jsonl", zero_journal)],
        );
        assert!(parse_vibe_file(&meta_file).is_empty());
    }
}

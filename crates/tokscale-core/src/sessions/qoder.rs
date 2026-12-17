//! Qoder & Qoder CN (Alibaba) session parser
//!
//! Parses JSONL session transcripts from:
//! - `~/.qoder/projects/<project_slug>/<sessionId>.jsonl` (or `$QODER_CONFIG_DIR/projects/...`)
//! - `~/.qoder-cn/projects/<project_slug>/<sessionId>.jsonl` (or `$QODERCN_CONFIG_DIR/projects/...`)
//! - Nested subagent transcripts under `<sessionId>/subagents/agent-<agentId>.jsonl`
//! - Structured model completion logs (`type: "model.response.completed"`) when configured
//!
//! Qoder and Qoder CN share the same agent transcript engine:
//! - When using custom/BYOK models (`modelSource === "custom"`) or when
//!   `QODER_EXPOSE_TOKEN_USAGE=1` (`QODERCN_EXPOSE_TOKEN_USAGE=1`) is enabled,
//!   `message.usage` contains authoritative token counts (`input_tokens`,
//!   `output_tokens`, `cache_read_input_tokens`, `cache_creation_input_tokens`,
//!   and `cache_creation.ephemeral_1h_input_tokens`).
//! - When using Qoder's managed models without token exposure enabled, Qoder
//!   scrubs `message.usage` (either omitting `usage` or zeroing out the token
//!   fields while retaining `credits` / `context_usage_ratio`). In that case,
//!   the parser prefers explicit prompt stats, then a calibrated context
//!   ratio, and finally a character estimate (~4 chars/token).

use super::utils::{
    estimate_tokens, extract_cache_write_1h, extract_i64, file_modified_timestamp_ms,
    for_each_json_line, open_readonly_sqlite_opt, parse_timestamp_value, session_id_from_path,
    sqlite_for_each_row_on, timestamp_secs_to_ms, workspace_key_from_path, SqliteScan,
};
use super::{
    normalize_agent_name, normalize_workspace_key, workspace_label_from_key, SharedStr,
    UnifiedMessage,
};
use crate::{pricing, provider_identity, CostSource, TokenBreakdown};
use serde::Deserialize;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Base parser version for Qoder and Qoder CN transcripts.
///
/// - Version 1: Initial parser implementation.
/// - Version 2: Walks ancestor directory tree to properly extract project
///   workspaces for deeply nested subagent transcripts, and avoids treating
///   internal telemetry fields as explicit provider overrides.
/// - Version 3: Removes speculative static model alias mappings for dynamic
///   Qoder slots (`dfmodel`, `gfmodel`, `qmodel`, `qfmodel`) so transcripts
///   preserve native model slot identifiers without assuming third-party
///   model upgrades.
/// - Version 4: Treats `qoder/` and `qoder-cn/` model prefixes as client
///   namespaces so BYOK rows retain their vendor attribution, and stops
///   attributing orphan transcripts to the `projects` layout directory.
/// - Version 5: Consults Qoder Desktop's `sessionMigration.sqlite` ledger so
///   imported external-client prefixes (e.g. Codex) are skipped instead of
///   triggering character-count fallback estimation, while keeping native
///   Qoder turns appended after import.
/// - Version 6: Native prompt counts include cache hits. Scrubbed usage can
///   recover the prompt size from a measured context window.
pub const QODER_PARSER_BASE_VERSION: u32 = 6;

const CLIENT_ID: &str = "qoder";
const DEFAULT_PROVIDER: &str = "qoder";
const DEFAULT_MODEL: &str = "auto";
const QODER_MIGRATION_SQLITE_BUSY_TIMEOUT: Duration = Duration::from_millis(2000);

/// Provenance for one Qoder transcript imported from an external client via
/// Qoder Desktop's `sessionMigration.sqlite` `migration_ledger` table.
#[derive(Debug, Clone, PartialEq, Eq)]
struct QoderMigrationImport {
    imported_at_ms: i64,
    emitted_line_count: usize,
    is_final_imported: bool,
}

impl QoderMigrationImport {
    fn supersedes(&self, existing: &Self) -> bool {
        (
            self.is_final_imported,
            self.imported_at_ms,
            self.emitted_line_count,
        ) > (
            existing.is_final_imported,
            existing.imported_at_ms,
            existing.emitted_line_count,
        )
    }
}

/// Read-only index of external-client imports loaded from Qoder Desktop's
/// `sessionMigration.sqlite` ledgers.
#[derive(Debug, Clone)]
pub struct QoderMigrationLedger {
    by_path: HashMap<String, QoderMigrationImport>,
    by_session_id: HashMap<String, QoderMigrationImport>,
    complete: bool,
}

impl Default for QoderMigrationLedger {
    fn default() -> Self {
        Self {
            by_path: HashMap::new(),
            by_session_id: HashMap::new(),
            complete: true,
        }
    }
}

fn is_external_migration_source_product(source_product: &str) -> bool {
    matches!(
        source_product.trim().to_ascii_lowercase().as_str(),
        "codex" | "cursor" | "kiroide" | "workbuddy"
    )
}

fn normalize_migration_path_key(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let resolved = std::fs::canonicalize(Path::new(trimmed))
        .ok()
        .and_then(|p| p.to_str().map(str::to_owned))
        .unwrap_or_else(|| trimmed.to_string());
    let without_verbatim = resolved
        .strip_prefix(r"\\?\")
        .or_else(|| resolved.strip_prefix("//?/"))
        .unwrap_or(&resolved);
    let slash_normalized = without_verbatim.replace('\\', "/");
    if cfg!(target_os = "windows") {
        Some(slash_normalized.to_ascii_lowercase())
    } else {
        Some(slash_normalized)
    }
}

fn is_qoder_subagent_path(path: &Path) -> bool {
    let in_subagents_dir = path
        .ancestors()
        .any(|a| a.file_name().and_then(|n| n.to_str()) == Some("subagents"));
    let is_agent_file = path
        .file_stem()
        .and_then(|s| s.to_str())
        .is_some_and(|stem| stem.starts_with("agent-"));
    in_subagents_dir || is_agent_file
}

fn normalize_migration_timestamp_ms(raw: i64) -> i64 {
    if raw <= 0 {
        0
    } else {
        timestamp_secs_to_ms(raw as f64)
    }
}

impl QoderMigrationLedger {
    pub fn load(db_paths: &[PathBuf]) -> Self {
        let mut ledger = Self::default();

        for db_path in db_paths {
            let Some(conn) = open_readonly_sqlite_opt(db_path) else {
                ledger.complete = false;
                continue;
            };
            let _ = conn.busy_timeout(QODER_MIGRATION_SQLITE_BUSY_TIMEOUT);

            let mut columns: HashSet<String> = HashSet::new();
            let mut pragma_decode_failed = false;
            let pragma_scan = sqlite_for_each_row_on(
                &conn,
                db_path,
                "PRAGMA table_info(migration_ledger)",
                None,
                &mut |row| match row.get::<_, String>(1) {
                    Ok(col) => {
                        columns.insert(col.to_ascii_lowercase());
                        Ok(())
                    }
                    Err(err) => {
                        pragma_decode_failed = true;
                        Err(err)
                    }
                },
            );
            if pragma_scan != SqliteScan::Ran || pragma_decode_failed {
                ledger.complete = false;
                continue;
            }
            if columns.is_empty() {
                continue;
            }
            if !(columns.contains("source_product")
                && columns.contains("target_session_id")
                && columns.contains("target_jsonl_path")
                && columns.contains("imported_at"))
            {
                // The table exists but not in a shape this parser can read,
                // so its provenance rows are unknown. Fail closed like an
                // unreadable database: estimates made while the ledger cannot
                // be interpreted must not be persisted.
                ledger.complete = false;
                continue;
            }

            let status_expr = if columns.contains("status") {
                "status"
            } else {
                "NULL"
            };
            let emitted_expr = if columns.contains("emitted_line_count") {
                "emitted_line_count"
            } else {
                "0"
            };
            let sql = format!(
                "SELECT source_product, target_session_id, target_jsonl_path, imported_at, {status_expr}, {emitted_expr} FROM migration_ledger"
            );

            let mut row_decode_failed = false;
            let scan = sqlite_for_each_row_on(&conn, db_path, &sql, None, &mut |row| {
                let decoded = (|| -> rusqlite::Result<_> {
                    let source_product: Option<String> = row.get(0)?;
                    let target_session_id: Option<String> = row.get(1)?;
                    let target_jsonl_path: Option<String> = row.get(2)?;
                    let imported_at: Option<i64> = row.get(3)?;
                    let status: Option<String> = row.get(4)?;
                    let emitted_line_count: Option<i64> = row.get(5)?;
                    Ok((
                        source_product,
                        target_session_id,
                        target_jsonl_path,
                        imported_at,
                        status,
                        emitted_line_count,
                    ))
                })();
                match decoded {
                    Ok((
                        source_product,
                        target_session_id,
                        target_jsonl_path,
                        imported_at,
                        status,
                        emitted_line_count,
                    )) => {
                        ledger.record_row(
                            source_product.as_deref(),
                            target_session_id.as_deref(),
                            target_jsonl_path.as_deref(),
                            imported_at.unwrap_or(0),
                            status.as_deref(),
                            emitted_line_count.unwrap_or(0),
                        );
                        Ok(())
                    }
                    Err(err) => {
                        row_decode_failed = true;
                        Err(err)
                    }
                }
            });
            if scan != SqliteScan::Ran || row_decode_failed {
                ledger.complete = false;
            }
        }

        ledger
    }

    /// False when any discovered migration ledger failed to open or finish
    /// scanning (e.g. transient `SQLITE_BUSY`), so callers avoid persisting
    /// unverified fallback estimates into the source cache.
    pub fn is_complete(&self) -> bool {
        self.complete
    }

    fn record_row(
        &mut self,
        source_product: Option<&str>,
        target_session_id: Option<&str>,
        target_jsonl_path: Option<&str>,
        imported_at: i64,
        status: Option<&str>,
        emitted_line_count: i64,
    ) {
        let Some(product) = source_product else {
            return;
        };
        if !is_external_migration_source_product(product) {
            return;
        }
        let emitted = usize::try_from(emitted_line_count.max(0)).unwrap_or(0);
        let path_trimmed = target_jsonl_path.map(str::trim).unwrap_or("");
        let status_lower = status.map(|s| s.trim().to_ascii_lowercase());
        let is_final_imported = match status_lower.as_deref() {
            Some("imported") | None => true,
            // An interrupted import after the transcript file was written leaves
            // status="partial" with a populated target_jsonl_path and line count.
            Some("partial") if !path_trimmed.is_empty() && emitted > 0 => false,
            _ => return,
        };

        let record = QoderMigrationImport {
            imported_at_ms: normalize_migration_timestamp_ms(imported_at),
            emitted_line_count: emitted,
            is_final_imported,
        };

        if let Some(path_key) = normalize_migration_path_key(path_trimmed) {
            let replace = self
                .by_path
                .get(&path_key)
                .is_none_or(|existing| record.supersedes(existing));
            if replace {
                self.by_path.insert(path_key, record.clone());
            }
        }
        if let Some(sid) = target_session_id.map(str::trim).filter(|s| !s.is_empty()) {
            let replace = self
                .by_session_id
                .get(sid)
                .is_none_or(|existing| record.supersedes(existing));
            if replace {
                self.by_session_id.insert(sid.to_string(), record);
            }
        }
    }

    fn is_empty(&self) -> bool {
        self.by_path.is_empty() && self.by_session_id.is_empty()
    }

    /// Returns `(import_record, matched_by_exact_path)`.
    fn lookup_for_path(
        &self,
        path: &Path,
        fallback_session_id: &str,
    ) -> Option<(&QoderMigrationImport, bool)> {
        if self.is_empty() {
            return None;
        }
        if let Some(path_str) = path.to_str() {
            if let Some(key) = normalize_migration_path_key(path_str) {
                if let Some(found) = self.by_path.get(&key) {
                    return Some((found, true));
                }
            }
        }
        if !is_qoder_subagent_path(path) {
            if let Some(found) = self.by_session_id.get(fallback_session_id) {
                return Some((found, false));
            }
        }
        None
    }

    fn lookup_by_session_id(&self, session_id: &str) -> Option<&QoderMigrationImport> {
        self.by_session_id.get(session_id)
    }
}

/// True for JSONL rows that Qoder Desktop's migration emitter counts in
/// `migration_ledger.emitted_line_count` (`user`, `assistant`, `system`, and
/// compact-summary `active-leaf` rows carrying `compactBoundaryUuid`).
/// Header/metadata lines (`workspace-directories`, `runtime-config`,
/// `migration-automation-manifest`, `migration-automation-run`) and the
/// trailing non-compact `active-leaf` footer are not counted.
fn is_migration_emitted_message_line(entry_type: &str, value: &Value) -> bool {
    match entry_type {
        "user" | "assistant" | "system" => true,
        "active-leaf" => value
            .get("compactBoundaryUuid")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty()),
        _ => false,
    }
}

/// Timestamp-boundary decision for a count-less ledger, shared by the `user`
/// and `assistant` fallback predicates. A row stamped before `imported_at` is
/// still imported; a row stamped at or after it proves the native tail. A row
/// without a timestamp proves nothing either way and stays suppressed:
/// exiting on it would estimate the rest of the imported history, which is
/// the inflation this suppression exists to prevent. A ledger with no usable
/// `imported_at` cannot bound the prefix at all, so it suppresses nothing.
fn timestamp_boundary_exits_prefix(record: &QoderMigrationImport, row_ts: Option<i64>) -> bool {
    if record.imported_at_ms > 0 {
        row_ts.is_some_and(|ts| ts >= record.imported_at_ms)
    } else {
        true
    }
}

fn find_non_null_usage<'a>(value: &'a Value, message_val: Option<&'a Value>) -> Option<&'a Value> {
    [
        message_val.and_then(|m| m.get("usage")),
        value.get("usage"),
        value.get("usageMetadata"),
        value.get("token_usage"),
    ]
    .into_iter()
    .flatten()
    .find(|u| !u.is_null())
}

#[derive(Debug, Deserialize)]
struct AgentMetaFile {
    #[serde(rename = "agentType", alias = "agent_type")]
    agent_type: Option<String>,
}

/// True for non-transcript files under the project tree that share the `.jsonl`
/// extension (`subagents/**/journal.jsonl` and `*.checkpoints.jsonl`).
fn should_skip_qoder_file(path: &Path) -> bool {
    let Some(file_name) = path.file_name().and_then(|n| n.to_str()) else {
        return true;
    };
    if file_name == "journal.jsonl"
        && path
            .ancestors()
            .any(|a| a.file_name().and_then(|n| n.to_str()) == Some("subagents"))
    {
        return true;
    }
    file_name.ends_with(".checkpoints.jsonl")
}

fn is_synthetic_placeholder_model(model: &str) -> bool {
    let trimmed = model.trim();
    trimmed.is_empty() || trimmed.eq_ignore_ascii_case("<synthetic>")
}

fn canonicalize_qoder_model_and_provider(
    raw_model: &str,
    explicit_provider: Option<&str>,
) -> (String, String) {
    let trimmed_model = raw_model.trim();
    // BYOK models in Qoder can be stored as `<provider>/<type>/<modelId>` or
    // `<provider>/<modelId>`. Qoder also qualifies models with its client name.
    let first_segment = trimmed_model.split('/').next().unwrap_or("");
    let client_qualified = trimmed_model.contains('/')
        && (first_segment.eq_ignore_ascii_case("qoder")
            || first_segment.eq_ignore_ascii_case("qoder-cn"));
    let prefix_provider = if trimmed_model.contains('/') && !client_qualified {
        provider_identity::canonical_provider(first_segment)
    } else {
        None
    };

    let bare_model = if prefix_provider.is_some() || client_qualified {
        trimmed_model
            .rsplit('/')
            .next()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(trimmed_model)
    } else {
        trimmed_model
    };

    let canonical_model = pricing::aliases::resolve_alias(bare_model)
        .unwrap_or(bare_model)
        .to_string();

    let explicit_canonical = explicit_provider
        .map(str::trim)
        .filter(|p| {
            !p.is_empty() && !p.eq_ignore_ascii_case("custom") && !p.eq_ignore_ascii_case("qoder")
        })
        .and_then(|p| provider_identity::canonical_provider(p).or_else(|| Some(p.to_lowercase())));

    let provider_id = explicit_canonical
        .or(prefix_provider)
        .or_else(|| {
            provider_identity::inferred_provider_from_model_delimited(&canonical_model)
                .map(str::to_string)
        })
        .or_else(|| {
            provider_identity::inferred_provider_from_model_delimited(trimmed_model)
                .map(str::to_string)
        })
        .unwrap_or_else(|| DEFAULT_PROVIDER.to_string());

    (canonical_model, provider_id)
}

fn extract_usage_breakdown(usage: &Value) -> Option<(TokenBreakdown, bool)> {
    let obj = usage.as_object()?;

    // Check Gemini/Qwen-style usageMetadata fields first if present
    if obj.contains_key("promptTokenCount") || obj.contains_key("candidatesTokenCount") {
        let prompt = extract_i64(obj.get("promptTokenCount")).unwrap_or(0).max(0);
        let candidates = extract_i64(obj.get("candidatesTokenCount"))
            .unwrap_or(0)
            .max(0);
        let thoughts = extract_i64(obj.get("thoughtsTokenCount"))
            .unwrap_or(0)
            .max(0);
        let cache_read = extract_i64(obj.get("cachedContentTokenCount"))
            .unwrap_or(0)
            .max(0);
        let total = extract_i64(obj.get("totalTokenCount"));

        if [prompt, candidates, thoughts, cache_read]
            .iter()
            .all(|&tokens| tokens == 0)
        {
            return None;
        }

        let input = if cache_read <= prompt {
            prompt - cache_read
        } else {
            prompt
        };
        let thoughts_in_candidates = thoughts > 0
            && match total {
                Some(0) => candidates > 0,
                Some(t) => t > 0 && t == prompt.saturating_add(candidates),
                None => false,
            };
        let (output, reasoning) = if thoughts_in_candidates {
            let r = thoughts.min(candidates);
            (candidates - r, r)
        } else {
            (candidates, thoughts)
        };

        return Some((
            TokenBreakdown {
                input,
                output,
                cache_read,
                cache_write: 0,
                cache_write_1h: 0,
                reasoning,
            },
            cache_read > 0,
        ));
    }

    let input = extract_i64(
        obj.get("input_tokens")
            .or_else(|| obj.get("inputTokens"))
            .or_else(|| obj.get("prompt_tokens"))
            .or_else(|| obj.get("promptTokens")),
    )
    .unwrap_or(0)
    .max(0);

    let output = extract_i64(
        obj.get("output_tokens")
            .or_else(|| obj.get("outputTokens"))
            .or_else(|| obj.get("completion_tokens"))
            .or_else(|| obj.get("completionTokens")),
    )
    .unwrap_or(0)
    .max(0);

    let cache_read = extract_i64(
        obj.get("cache_read_input_tokens")
            .or_else(|| obj.get("cacheReadInputTokens"))
            .or_else(|| obj.get("cache_read_tokens"))
            .or_else(|| obj.get("cacheReadTokens")),
    )
    .unwrap_or(0)
    .max(0);

    let cache_write = extract_i64(
        obj.get("cache_creation_input_tokens")
            .or_else(|| obj.get("cacheCreationInputTokens"))
            .or_else(|| obj.get("cache_write_tokens"))
            .or_else(|| obj.get("cacheWriteTokens")),
    )
    .unwrap_or(0)
    .max(0);

    let cache_write_1h = extract_cache_write_1h(usage).max(0);

    let reasoning = extract_i64(
        obj.get("thinking_tokens")
            .or_else(|| obj.get("thinkingTokens"))
            .or_else(|| obj.get("reasoning_tokens"))
            .or_else(|| obj.get("reasoningTokens")),
    )
    .unwrap_or(0)
    .max(0);

    if [
        input,
        output,
        cache_read,
        cache_write,
        cache_write_1h,
        reasoning,
    ]
    .iter()
    .all(|&tokens| tokens == 0)
    {
        return None;
    }

    let reports_cache_split = obj.contains_key("cache_read_input_tokens")
        || obj.contains_key("cacheReadInputTokens")
        || obj.contains_key("cache_creation_input_tokens")
        || obj.contains_key("cacheCreationInputTokens")
        || cache_read > 0
        || cache_write > 0;

    Some((
        TokenBreakdown {
            input,
            output,
            cache_read,
            cache_write: cache_write.max(cache_write_1h),
            cache_write_1h,
            reasoning,
        },
        reports_cache_split,
    ))
}

/// Count characters in a message content payload (`text`, `tool_use`, `tool_result`,
/// and `thinking` blocks), returning `(regular_chars, reasoning_chars)`.
fn count_content_chars(content: Option<&Value>) -> (usize, usize) {
    let Some(content) = content else {
        return (0, 0);
    };
    if let Some(s) = content.as_str() {
        return (s.chars().count(), 0);
    }
    let Some(blocks) = content.as_array() else {
        return (0, 0);
    };

    let mut regular = 0usize;
    let mut reasoning = 0usize;
    for block in blocks {
        let block_type = block.get("type").and_then(Value::as_str).unwrap_or("");
        match block_type {
            "thinking" => {
                if let Some(thinking) = block
                    .get("thinking")
                    .or_else(|| block.get("text"))
                    .and_then(Value::as_str)
                {
                    reasoning += thinking.chars().count();
                }
            }
            "tool_use" => {
                if let Some(name) = block.get("name").and_then(Value::as_str) {
                    regular += name.chars().count();
                }
                if let Some(input) = block.get("input") {
                    if let Some(s) = input.as_str() {
                        regular += s.chars().count();
                    } else if let Ok(serialized) = serde_json::to_string(input) {
                        regular += serialized.chars().count();
                    }
                }
            }
            "tool_result" => {
                let (sub_reg, sub_reas) = count_content_chars(block.get("content"));
                regular += sub_reg;
                reasoning += sub_reas;
            }
            _ => {
                if let Some(text) = block
                    .get("text")
                    .or_else(|| block.get("content"))
                    .and_then(Value::as_str)
                {
                    regular += text.chars().count();
                }
            }
        }
    }
    (regular, reasoning)
}

fn resolve_subagent_name(
    path: &Path,
    is_sidechain: bool,
    agent_id: Option<&str>,
) -> Option<String> {
    let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("");
    let in_subagents_dir = path
        .ancestors()
        .any(|a| a.file_name().and_then(|n| n.to_str()) == Some("subagents"));
    let is_agent_file = stem.starts_with("agent-") || in_subagents_dir;

    if !is_sidechain && !is_agent_file && agent_id.is_none() {
        return None;
    }

    if !stem.is_empty() {
        let meta_path = path.with_file_name(format!("{stem}.meta.json"));
        if let Ok(text) = std::fs::read_to_string(&meta_path) {
            if let Ok(meta) = serde_json::from_str::<AgentMetaFile>(&text) {
                if let Some(agent_type) = meta.agent_type.as_deref() {
                    if !agent_type.trim().is_empty() {
                        return Some(normalize_agent_name(agent_type));
                    }
                }
            }
        }
    }

    if let Some(id) = agent_id.map(str::trim).filter(|id| !id.is_empty()) {
        return Some(normalize_agent_name(id));
    }

    if let Some(stripped) = stem.strip_prefix("agent-") {
        if !stripped.trim().is_empty() {
            return Some(normalize_agent_name(stripped));
        }
    }

    Some(normalize_agent_name("qoder-subagent"))
}

struct AssembledAssistantTurn {
    raw_model: String,
    canonical_model: String,
    provider_id: String,
    session_id: String,
    parent_session_id: Option<String>,
    timestamp: i64,
    duration_ms: Option<i64>,
    is_turn_start: bool,
    dedup_key: String,
    workspace_key: Option<String>,
    workspace_label: Option<String>,
    agent: Option<String>,
    authoritative_tokens: Option<TokenBreakdown>,
    reports_cache_split: bool,
    input_context_chars: usize,
    output_chars: usize,
    reasoning_chars: usize,
    prompt_token_hint: Option<i64>,
    native_prompt: Option<NativePrompt>,
}

/// Only Qoder's native counters are cache-inclusive. A Claude-shaped
/// transcript on its own is insufficient evidence of this convention.
#[derive(Clone, Copy)]
struct NativePrompt {
    ratio: f64,
    measured: i64,
}

impl NativePrompt {
    fn from_usage(usage: &Value) -> Option<Self> {
        let ratio = usage.get("context_usage_ratio")?.as_f64()?;
        // Gemini counters already exclude cache hits in extract_usage_breakdown.
        if usage.get("promptTokenCount").is_some() || usage.get("candidatesTokenCount").is_some() {
            return None;
        }
        let measured = match usage.get("input_tokens") {
            None | Some(Value::Null) => 0,
            Some(value) => extract_i64(Some(value))?,
        };
        (ratio > 0.0 && ratio <= 1.0 && measured >= 0).then_some(Self { ratio, measured })
    }

    fn window(self) -> Option<i64> {
        let window = (self.measured as f64 / self.ratio).round();
        // A tiny or corrupted ratio must never create a gigantic estimate.
        // This is a sanity ceiling for inference, not a default context size.
        (1.0..=16_777_216.0)
            .contains(&window)
            .then_some(window as i64)
    }
}

/// Calibrate after assembly: a measured request may come *after* scrubbed
/// requests. Never borrow a window across a model switch or subagent. A
/// contradictory sample makes this scope ineligible for reconstruction.
fn normalize_native_prompts(turns: &mut [AssembledAssistantTurn]) {
    let scope = |turn: &AssembledAssistantTurn| {
        (
            turn.session_id.clone(),
            turn.parent_session_id.clone(),
            turn.raw_model.clone(),
            turn.provider_id.clone(),
        )
    };
    let mut windows = HashMap::new();
    for turn in turns.iter() {
        let Some(sample) = turn.native_prompt else {
            continue;
        };
        let Some(window) = sample.window() else {
            continue;
        };
        if !turn.authoritative_tokens.as_ref().is_some_and(|tokens| {
            tokens.input == sample.measured && tokens.cache_read <= sample.measured
        }) {
            continue;
        }
        windows
            .entry(scope(turn))
            .and_modify(|known| {
                if *known != Some(window) {
                    *known = None;
                }
            })
            .or_insert(Some(window));
    }

    for turn in turns {
        let Some(sample) = turn.native_prompt else {
            continue;
        };
        // Use the measured input if present. Scrubbing may remove just
        // that bucket while leaving output, reasoning and cache counts intact.
        let prompt = if sample.measured > 0 {
            Some(sample.measured)
        } else {
            turn.prompt_token_hint.or_else(|| {
                let window = windows.get(&scope(turn)).copied().flatten()?;
                Some((sample.ratio * window as f64).round() as i64)
            })
        };
        let Some(prompt) = prompt else { continue };
        if let Some(tokens) = &mut turn.authoritative_tokens {
            // Merge snapshots before subtracting cache reads, exactly once.
            if tokens.input == sample.measured && tokens.cache_read <= prompt {
                tokens.input = prompt - tokens.cache_read;
            }
        } else {
            turn.prompt_token_hint = Some(prompt);
        }
    }
}

impl AssembledAssistantTurn {
    fn merge_usage(
        &mut self,
        breakdown: Option<(TokenBreakdown, bool)>,
        sample: Option<NativePrompt>,
    ) {
        if let Some((tokens, split)) = breakdown {
            self.merge_authoritative(tokens, split);
        }
        if let Some(sample) = sample {
            if self
                .native_prompt
                .is_none_or(|prior| prior.measured <= sample.measured)
            {
                self.native_prompt = Some(sample);
            }
        }
    }

    fn merge_authoritative(&mut self, incoming: TokenBreakdown, incoming_split: bool) {
        if let Some(existing) = &mut self.authoritative_tokens {
            match (incoming_split, self.reports_cache_split) {
                (true, false) => {
                    existing.input = incoming.input;
                }
                (false, true) => {}
                (true, true) | (false, false) => {
                    existing.input = existing.input.max(incoming.input);
                }
            }
            existing.output = existing.output.max(incoming.output);
            existing.cache_read = existing.cache_read.max(incoming.cache_read);
            existing.cache_write = existing.cache_write.max(incoming.cache_write);
            existing.cache_write_1h = existing.cache_write_1h.max(incoming.cache_write_1h);
            existing.reasoning = existing.reasoning.max(incoming.reasoning);
            self.reports_cache_split |= incoming_split;
        } else {
            self.authoritative_tokens = Some(incoming);
            self.reports_cache_split = incoming_split;
        }
    }

    fn into_unified_message(self) -> Option<UnifiedMessage> {
        let mut tokens = if let Some(mut auth) = self.authoritative_tokens {
            auth.cache_write_1h = auth.cache_write_1h.min(auth.cache_write);
            auth
        } else {
            let estimated_input = self
                .prompt_token_hint
                .filter(|&n| n > 0)
                .unwrap_or_else(|| estimate_tokens(self.input_context_chars));
            let estimated_output = estimate_tokens(self.output_chars);
            let estimated_reasoning = estimate_tokens(self.reasoning_chars);
            TokenBreakdown {
                input: estimated_input,
                output: estimated_output,
                cache_read: 0,
                cache_write: 0,
                cache_write_1h: 0,
                reasoning: estimated_reasoning,
            }
        };

        if tokens.total() == 0 {
            return None;
        }
        tokens.cache_write_1h = tokens.cache_write_1h.min(tokens.cache_write);

        let mut msg = UnifiedMessage::new_with_dedup(
            CLIENT_ID,
            self.canonical_model,
            self.provider_id,
            self.session_id,
            self.timestamp,
            tokens,
            0.0,
            Some(self.dedup_key),
        );
        msg.preserve_pricing_model(&self.raw_model);
        msg.cost_source = CostSource::Estimated;
        msg.is_turn_start = self.is_turn_start;
        msg.duration_ms = self.duration_ms;
        msg.agent = self.agent.map(SharedStr::from);
        msg.parent_session_id = self.parent_session_id.map(SharedStr::from);
        msg.set_workspace(self.workspace_key, self.workspace_label);
        Some(msg)
    }
}

fn workspace_key_from_qoder_path(path: &Path) -> Option<String> {
    let parent = path.parent()?;

    // 1. Extract project directory when path is under `projects/<project>/...`
    let components: Vec<&str> = parent
        .components()
        .filter_map(|c| c.as_os_str().to_str())
        .collect();

    for window in components.windows(2).rev() {
        if window[0] == "projects" && !window[1].is_empty() && window[1] != "subagents" {
            if let Some(key) = normalize_workspace_key(window[1]) {
                return Some(key);
            }
        }
    }

    // 2. If path is a subagent transcript under `<project>/<session>/subagents/`
    // (outside of a `projects/` directory), walk up past `subagents` and the
    // session directory to the project directory.
    let mut current = Some(parent);
    while let Some(dir) = current {
        if dir.file_name().and_then(|n| n.to_str()) == Some("subagents") {
            if let Some(project_dir) = dir.parent().and_then(|p| p.parent()) {
                if let Some(name) = project_dir.file_name().and_then(|n| n.to_str()) {
                    if name != "projects" {
                        if let Some(key) = normalize_workspace_key(name) {
                            return Some(key);
                        }
                    }
                }
            }
            break;
        }
        current = dir.parent();
    }

    // 3. Fallback to standard parent directory workspace key, filtering out layout directories
    workspace_key_from_path(path).filter(|k| k != "subagents" && k != "projects")
}

/// Parse a Qoder or Qoder CN `.jsonl` transcript file into [`UnifiedMessage`] records.
pub fn parse_qoder_file(path: &Path) -> Vec<UnifiedMessage> {
    parse_qoder_file_with_migration_ledger(path, &QoderMigrationLedger::default())
}

/// Parse a Qoder or Qoder CN `.jsonl` transcript file while suppressing
/// fallback token estimation on imported external-client history prefixes
/// recorded in Qoder Desktop's `sessionMigration.sqlite` ledger.
pub fn parse_qoder_file_with_migration_ledger(
    path: &Path,
    migration_ledger: &QoderMigrationLedger,
) -> Vec<UnifiedMessage> {
    if should_skip_qoder_file(path) {
        return Vec::new();
    }

    let fallback_timestamp = file_modified_timestamp_ms(path);
    let fallback_session_id = session_id_from_path(path);
    let is_subagent_file = is_qoder_subagent_path(path);
    let path_workspace_key = workspace_key_from_qoder_path(path);
    let path_workspace_label = path_workspace_key
        .as_deref()
        .and_then(workspace_label_from_key);

    let (mut active_import, mut import_matched_by_path) =
        match migration_ledger.lookup_for_path(path, &fallback_session_id) {
            Some((record, matched_by_path)) => (Some(record), matched_by_path),
            None => (None, false),
        };
    let mut in_imported_prefix = active_import.is_some();
    let mut imported_msg_lines_seen: usize = 0;
    let mut imported_assistant_msg_ids: HashSet<String> = HashSet::new();

    let mut session_id: Option<String> = None;
    let mut workspace_key = path_workspace_key;
    let mut workspace_label = path_workspace_label;
    let mut session_runtime_model: Option<String> = None;
    let mut last_business_model: Option<String> = None;
    let mut active_model: Option<String> = None;
    let mut active_provider: Option<String> = None;
    let mut context_chars: usize = 0;
    let mut pending_turn_start = false;
    let mut pending_request_start_ms: Option<i64> = None;
    let mut pending_prompt_token_hint: Option<i64> = None;
    let mut sidechain_agent_cache: Option<String> = None;

    let mut turns: Vec<AssembledAssistantTurn> = Vec::new();
    let mut turn_index_by_key: HashMap<String, usize> = HashMap::new();
    let mut anonymous_turn_counter: usize = 0;

    for_each_json_line(path, &mut |_line_idx, trimmed| {
        let mut bytes = trimmed.as_bytes().to_vec();
        let Ok(value) = simd_json::from_slice::<Value>(&mut bytes) else {
            return;
        };

        let entry_type = value
            .get("type")
            .or_else(|| value.get("role"))
            .and_then(Value::as_str)
            .unwrap_or("");

        let row_is_subagent = value
            .get("isSidechain")
            .and_then(Value::as_bool)
            .unwrap_or(false)
            || value
                .get("agentId")
                .and_then(Value::as_str)
                .map(str::trim)
                .is_some_and(|s| !s.is_empty());

        // If a non-standard subagent file initially matched the parent's ledger
        // row only via session-ID fallback (e.g. from an earlier header line),
        // cancel that fallback as soon as row-level sidechain metadata appears.
        if row_is_subagent && active_import.is_some() && !import_matched_by_path && turns.is_empty()
        {
            active_import = None;
            in_imported_prefix = false;
        }

        if session_id.is_none() {
            if let Some(sid) = value
                .get("sessionId")
                .or_else(|| value.get("session_id"))
                .or_else(|| value.get("ids").and_then(|ids| ids.get("session_id")))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                session_id = Some(sid.to_string());
                if active_import.is_none()
                    && !is_subagent_file
                    && !row_is_subagent
                    && turns.is_empty()
                {
                    if let Some(found) = migration_ledger.lookup_by_session_id(sid) {
                        active_import = Some(found);
                        import_matched_by_path = false;
                        in_imported_prefix = true;
                    }
                }
            }
        }

        if let Some(record) = active_import.filter(|_| in_imported_prefix) {
            if is_migration_emitted_message_line(entry_type, &value) {
                imported_msg_lines_seen = imported_msg_lines_seen.saturating_add(1);
            }
            let exit_prefix = match entry_type {
                "model.response.completed" => true,
                "assistant" => {
                    let message_val = value.get("message");
                    // Only a usable breakdown proves native metering. Qoder's
                    // own emitter writes scrubbed all-zero usage objects for
                    // un-metered turns; treating those as usage would exit the
                    // imported prefix and estimate the imported history.
                    let has_usable_usage = find_non_null_usage(&value, message_val)
                        .and_then(extract_usage_breakdown)
                        .is_some();
                    if has_usable_usage {
                        true
                    } else if record.emitted_line_count > 0 {
                        // When the ledger recorded an emitted message-line count,
                        // treat that count as the exact imported-prefix boundary.
                        imported_msg_lines_seen > record.emitted_line_count
                    } else {
                        // Without an emitted line count (e.g. a minimal ledger
                        // schema), fall back to historical pre-import timestamps
                        // and already-seen imported message fragments.
                        let msg_id = message_val
                            .and_then(|m| m.get("id"))
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty());
                        if msg_id.is_some_and(|id| imported_assistant_msg_ids.contains(id)) {
                            false
                        } else {
                            let row_ts = value.get("timestamp").and_then(parse_timestamp_value);
                            timestamp_boundary_exits_prefix(record, row_ts)
                        }
                    }
                }
                "user" => {
                    if record.emitted_line_count > 0 {
                        imported_msg_lines_seen > record.emitted_line_count
                    } else {
                        let row_ts = value.get("timestamp").and_then(parse_timestamp_value);
                        timestamp_boundary_exits_prefix(record, row_ts)
                    }
                }
                _ => false,
            };
            if exit_prefix {
                in_imported_prefix = false;
            }
        }

        if let Some(cwd) = value
            .get("cwd")
            .or_else(|| value.get("relocatedCwd"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if let Some(key) = normalize_workspace_key(cwd) {
                workspace_label = workspace_label_from_key(&key);
                workspace_key = Some(key);
            }
        }

        match entry_type {
            "runtime-config" => {
                if let Some(m) = value
                    .get("model")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|m| !is_synthetic_placeholder_model(m))
                {
                    if !m.eq_ignore_ascii_case("auto") {
                        session_runtime_model = Some(m.to_string());
                        active_model = Some(m.to_string());
                        last_business_model = Some(m.to_string());
                    }
                }
                if let Some(p) = value
                    .get("provider")
                    .or_else(|| value.get("providerId"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|p| !p.is_empty())
                {
                    active_provider = Some(p.to_string());
                }
            }
            "token-stats" => {
                if let Some(prompt_tokens) = extract_i64(value.get("promptTokenCount")) {
                    if prompt_tokens > 0 {
                        pending_prompt_token_hint = Some(prompt_tokens);
                    }
                }
            }
            "user" => {
                let message_val = value.get("message");
                if let Some(bmk) = value
                    .get("businessModelKey")
                    .or_else(|| message_val.and_then(|m| m.get("businessModelKey")))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("auto"))
                {
                    last_business_model = Some(bmk.to_string());
                    active_model = Some(bmk.to_string());
                }

                let content_val = message_val
                    .and_then(|m| m.get("content"))
                    .or_else(|| value.get("content"));
                let (reg_chars, reas_chars) = count_content_chars(content_val);
                context_chars = context_chars.saturating_add(reg_chars.saturating_add(reas_chars));

                let is_synthetic = value
                    .get("isSynthetic")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
                    || value
                        .get("isMeta")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                let is_tool_result = content_val.and_then(Value::as_array).is_some_and(|arr| {
                    arr.iter()
                        .any(|b| b.get("type").and_then(Value::as_str) == Some("tool_result"))
                });

                if !in_imported_prefix {
                    if !is_synthetic && !is_tool_result {
                        pending_turn_start = true;
                    }
                    if let Some(ts) = value.get("timestamp").and_then(parse_timestamp_value) {
                        pending_request_start_ms = Some(ts);
                    }
                }
            }
            "model.response.completed" => {
                // Structured session segment log entry (`logs/sessions/<project>/<session>/segments/<runId>.jsonl`)
                let Some(data) = value.get("data") else {
                    return;
                };
                let usage = extract_usage_breakdown(data);
                let native_prompt = NativePrompt::from_usage(data);
                if usage.is_none() && native_prompt.is_none() {
                    return;
                }
                let raw_model_candidate = data
                    .get("model")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|m| !m.is_empty());

                let raw_model = match raw_model_candidate {
                    Some(m) if !m.eq_ignore_ascii_case("auto") => m,
                    _ => last_business_model
                        .as_deref()
                        .or(session_runtime_model.as_deref())
                        .or(active_model.as_deref())
                        .or(raw_model_candidate)
                        .unwrap_or(DEFAULT_MODEL),
                };

                if is_synthetic_placeholder_model(raw_model) {
                    return;
                }
                let explicit_provider = data
                    .get("provider")
                    .and_then(Value::as_str)
                    .or(active_provider.as_deref());
                let (canonical_model, provider_id) =
                    canonicalize_qoder_model_and_provider(raw_model, explicit_provider);

                let resolved_session = session_id
                    .clone()
                    .unwrap_or_else(|| fallback_session_id.clone());
                let req_id = value
                    .get("request_id")
                    .or_else(|| data.get("request_id"))
                    .or_else(|| value.get("ids").and_then(|ids| ids.get("request_id")))
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty());

                let turn_key = if let Some(req) = req_id {
                    format!("req:{req}")
                } else {
                    let idx = anonymous_turn_counter;
                    anonymous_turn_counter += 1;
                    format!("log:{resolved_session}:{idx}")
                };

                let parsed_ts = value
                    .get("ts")
                    .or_else(|| value.get("timestamp"))
                    .and_then(parse_timestamp_value)
                    .unwrap_or(fallback_timestamp);

                if let Some(&existing_idx) = turn_index_by_key.get(&turn_key) {
                    turns[existing_idx].merge_usage(usage, native_prompt);
                } else {
                    let idx = turns.len();
                    turn_index_by_key.insert(turn_key.clone(), idx);
                    turns.push(AssembledAssistantTurn {
                        raw_model: raw_model.to_string(),
                        canonical_model,
                        provider_id,
                        session_id: resolved_session,
                        parent_session_id: None,
                        timestamp: parsed_ts,
                        duration_ms: None,
                        is_turn_start: pending_turn_start,
                        dedup_key: format!("qoder:{turn_key}"),
                        workspace_key: workspace_key.clone(),
                        workspace_label: workspace_label.clone(),
                        agent: None,
                        reports_cache_split: usage.as_ref().is_some_and(|(_, split)| *split),
                        authoritative_tokens: usage.map(|(tokens, _)| tokens),
                        input_context_chars: 0,
                        output_chars: 0,
                        reasoning_chars: 0,
                        prompt_token_hint: pending_prompt_token_hint.take(),
                        native_prompt,
                    });
                    pending_turn_start = false;
                }
            }
            "assistant" => {
                if in_imported_prefix {
                    let message_val = value.get("message");
                    if active_import.is_some_and(|record| record.emitted_line_count == 0) {
                        if let Some(mid) = message_val
                            .and_then(|m| m.get("id"))
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                        {
                            imported_assistant_msg_ids.insert(mid.to_string());
                        }
                    }
                    let content_val = message_val
                        .and_then(|m| m.get("content"))
                        .or_else(|| value.get("content"));
                    let (out_chars, reas_chars) = count_content_chars(content_val);
                    context_chars =
                        context_chars.saturating_add(out_chars.saturating_add(reas_chars));
                    pending_turn_start = false;
                    pending_request_start_ms = None;
                    pending_prompt_token_hint = None;
                    return;
                }

                if value
                    .get("isApiErrorMessage")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
                {
                    return;
                }

                let message_val = value.get("message");
                let raw_model_opt = message_val
                    .and_then(|m| m.get("model"))
                    .or_else(|| value.get("model"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty());

                if let Some(m) = raw_model_opt {
                    if is_synthetic_placeholder_model(m) {
                        return;
                    }
                    if !m.eq_ignore_ascii_case("auto") {
                        active_model = Some(m.to_string());
                    }
                }

                let assistant_bmk = value
                    .get("businessModelKey")
                    .or_else(|| message_val.and_then(|m| m.get("businessModelKey")))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("auto"));

                if let Some(bmk) = assistant_bmk {
                    last_business_model = Some(bmk.to_string());
                }

                // In Qoder 1.1.82 - 1.1.85+, assistant turns carry generic model: "auto".
                // Resolve actual model using user.businessModelKey (preceding user turn)
                // or fallback to runtime-config.model (session-wide).
                let raw_model = match raw_model_opt {
                    Some(m) if !m.eq_ignore_ascii_case("auto") => m.to_string(),
                    _ => assistant_bmk
                        .or(last_business_model.as_deref())
                        .or(session_runtime_model.as_deref())
                        .or(active_model.as_deref())
                        .or(raw_model_opt)
                        .unwrap_or(DEFAULT_MODEL)
                        .to_string(),
                };

                if !raw_model.eq_ignore_ascii_case("auto") {
                    active_model = Some(raw_model.clone());
                }

                let explicit_provider = message_val
                    .and_then(|m| {
                        m.get("providerId")
                            .or_else(|| m.get("provider_id"))
                            .or_else(|| m.get("provider"))
                    })
                    .or_else(|| {
                        value
                            .get("providerId")
                            .or_else(|| value.get("provider_id"))
                            .or_else(|| value.get("provider"))
                    })
                    .and_then(Value::as_str)
                    .or(active_provider.as_deref());

                let (canonical_model, provider_id) =
                    canonicalize_qoder_model_and_provider(&raw_model, explicit_provider);

                let content_val = message_val
                    .and_then(|m| m.get("content"))
                    .or_else(|| value.get("content"));
                let (out_chars, reas_chars) = count_content_chars(content_val);

                let usage_val = find_non_null_usage(&value, message_val);
                let usage_breakdown = usage_val.and_then(extract_usage_breakdown);
                let native_prompt = usage_val.and_then(NativePrompt::from_usage);

                let msg_id = message_val
                    .and_then(|m| m.get("id"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                let req_id = value
                    .get("requestId")
                    .or_else(|| value.get("request_id"))
                    .or_else(|| usage_val.and_then(|u| u.get("request_id")))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                let uuid = value
                    .get("uuid")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty());

                let resolved_session = session_id
                    .clone()
                    .unwrap_or_else(|| fallback_session_id.clone());

                // Group multi-block streaming fragments of the same API call by
                // `message.id` (or `request_id` when `message.id` is absent).
                // When neither is present, fall back to `uuid` or positional index.
                let turn_key = if let Some(mid) = msg_id {
                    format!("msg:{mid}")
                } else if let Some(rid) = req_id {
                    format!("req:{rid}")
                } else if let Some(u) = uuid {
                    format!("uuid:{u}")
                } else {
                    let idx = anonymous_turn_counter;
                    anonymous_turn_counter += 1;
                    format!("session:{resolved_session}:{idx}")
                };

                let parsed_ts = value.get("timestamp").and_then(parse_timestamp_value);

                if let Some(&existing_idx) = turn_index_by_key.get(&turn_key) {
                    let turn = &mut turns[existing_idx];
                    turn.merge_usage(usage_breakdown, native_prompt);
                    turn.output_chars = turn.output_chars.saturating_add(out_chars);
                    turn.reasoning_chars = turn.reasoning_chars.saturating_add(reas_chars);
                    if let Some(ts) = parsed_ts {
                        if ts >= turn.timestamp {
                            let dur = ts.saturating_sub(turn.timestamp);
                            if dur > 0 {
                                turn.duration_ms = Some(turn.duration_ms.unwrap_or(0).max(dur));
                            }
                        }
                    }
                    context_chars =
                        context_chars.saturating_add(out_chars.saturating_add(reas_chars));
                    return;
                }

                let is_sidechain = value
                    .get("isSidechain")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let entry_agent_id = value
                    .get("agentId")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                // Only a dedicated subagent transcript has a file-wide agent.
                // Inline sidechains must not change the scope of later parent rows.
                let agent = if is_subagent_file {
                    if sidechain_agent_cache.is_none() {
                        sidechain_agent_cache =
                            resolve_subagent_name(path, is_sidechain, entry_agent_id);
                    }
                    sidechain_agent_cache.clone()
                } else if row_is_subagent {
                    resolve_subagent_name(path, is_sidechain, entry_agent_id)
                } else {
                    None
                };

                let (effective_session_id, parent_session_id) =
                    if row_is_subagent || is_subagent_file {
                        let subagent_session = entry_agent_id
                            .map(|aid| format!("{resolved_session}:agent:{aid}"))
                            .unwrap_or_else(|| fallback_session_id.clone());
                        (subagent_session, Some(resolved_session))
                    } else {
                        (resolved_session, None)
                    };

                let timestamp = pending_request_start_ms
                    .unwrap_or_else(|| parsed_ts.unwrap_or(fallback_timestamp));
                let duration_ms = match (pending_request_start_ms, parsed_ts) {
                    (Some(start), Some(end)) if end > start => Some(end - start),
                    _ => None,
                };

                let input_snapshot = context_chars;
                context_chars = context_chars.saturating_add(out_chars.saturating_add(reas_chars));

                let (authoritative_tokens, reports_cache_split) = match usage_breakdown {
                    Some((b, s)) => (Some(b), s),
                    None => (None, false),
                };

                let idx = turns.len();
                turn_index_by_key.insert(turn_key.clone(), idx);
                turns.push(AssembledAssistantTurn {
                    raw_model,
                    canonical_model,
                    provider_id,
                    session_id: effective_session_id,
                    parent_session_id,
                    timestamp,
                    duration_ms,
                    is_turn_start: pending_turn_start,
                    dedup_key: format!("qoder:{turn_key}"),
                    workspace_key: workspace_key.clone(),
                    workspace_label: workspace_label.clone(),
                    agent,
                    authoritative_tokens,
                    reports_cache_split,
                    input_context_chars: input_snapshot,
                    output_chars: out_chars,
                    reasoning_chars: reas_chars,
                    prompt_token_hint: pending_prompt_token_hint.take(),
                    native_prompt,
                });

                pending_turn_start = false;
                pending_request_start_ms = None;
            }
            _ => {}
        }
    });

    normalize_native_prompts(&mut turns);
    turns
        .into_iter()
        .filter_map(AssembledAssistantTurn::into_unified_message)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use tempfile::{NamedTempFile, TempDir};

    fn native_turns(rows: &[(&str, &str, Value)]) -> Vec<UnifiedMessage> {
        let mut file = NamedTempFile::new().unwrap();
        writeln!(
            file,
            "{}",
            serde_json::json!({
                "type": "user", "message": {"role": "user", "content": "a".repeat(400)}
            })
        )
        .unwrap();
        for (id, model, usage) in rows {
            writeln!(file, "{}", serde_json::json!({
                "type":"assistant", "sessionId":"s",
                "message":{"id":id, "role":"assistant", "model":model, "content":"text", "usage":usage}
            })).unwrap();
        }
        parse_qoder_file(file.path())
    }

    #[test]
    fn qoder_reconstructs_scrubbed_usage_from_later_native_measurements() {
        use serde_json::json;
        let rows = native_turns(&[
            (
                "a",
                "qmodel",
                json!({"input_tokens":0, "context_usage_ratio":0.13201}),
            ),
            (
                "b",
                "qmodel",
                json!({"input_tokens":100000, "context_usage_ratio":0.5, "cache_read_input_tokens":0}),
            ),
            (
                "b",
                "qmodel",
                json!({"input_tokens":100000, "context_usage_ratio":0.5, "cache_read_input_tokens":97500, "output_tokens":50}),
            ),
            (
                "c",
                "qmodel",
                json!({"input_tokens":2000, "context_usage_ratio":0.01, "cache_read_input_tokens":2000}),
            ),
            (
                "d",
                "other",
                json!({"input_tokens":0, "context_usage_ratio":0.5}),
            ),
        ]);
        assert_eq!(rows.len(), 4);
        assert_eq!(rows[0].tokens.input, 26402);
        assert_eq!(rows[0].tokens.output, 1);
        assert_eq!(rows[1].tokens.input, 2500);
        assert_eq!(rows[1].tokens.cache_read, 97500);
        assert_eq!(rows[1].tokens.total(), 100050);
        assert_eq!(rows[2].tokens.input, 0);
        assert_eq!(rows[2].tokens.cache_read, 2000);
        assert_eq!(rows[3].tokens.input, 104);
    }

    #[test]
    fn qoder_does_not_infer_from_invalid_or_conflicting_measurements() {
        use serde_json::json;
        for ratio in [0.0, -0.5, 1.1, 1e-20] {
            let rows = native_turns(&[
                (
                    "a",
                    "m",
                    json!({"input_tokens":0,"context_usage_ratio":0.5}),
                ),
                (
                    "b",
                    "m",
                    json!({"input_tokens":1000,"context_usage_ratio":ratio}),
                ),
            ]);
            assert_eq!(rows[0].tokens.input, 100);
        }
        let rows = native_turns(&[
            (
                "a",
                "m",
                json!({"input_tokens":0, "context_usage_ratio":0.5}),
            ),
            (
                "b",
                "m",
                json!({"input_tokens":1000, "context_usage_ratio":0.1}),
            ),
            (
                "c",
                "m",
                json!({"input_tokens":2000, "context_usage_ratio":0.1}),
            ),
            (
                "d",
                "m",
                json!({"input_tokens":20, "cache_read_input_tokens":30, "context_usage_ratio":0.25}),
            ),
            (
                "e",
                "m",
                json!({"input_tokens":80, "cache_read_input_tokens":30}),
            ),
        ]);
        assert_eq!(rows[0].tokens.input, 100);
        assert_eq!(rows[3].tokens.input, 20);
        assert_eq!(rows[4].tokens.input, 80);
    }

    #[test]
    fn qoder_recovers_partial_native_input_without_replacing_other_buckets() {
        let mut file = NamedTempFile::new().unwrap();
        let jsonl = r#"{"type":"token-stats","promptTokenCount":500}
{"type":"assistant","message":{"id":"a","model":"m","usage":{"context_usage_ratio":0.5,"output_tokens":30,"cache_read_input_tokens":100,"cache_creation_input_tokens":15}}}
{"type":"assistant","message":{"id":"b","model":"m","usage":{"context_usage_ratio":0.25,"input_tokens":0,"output_tokens":20,"cache_read_input_tokens":200}}}
{"type":"assistant","message":{"id":"c","model":"m","usage":{"context_usage_ratio":0.5,"input_tokens":2000}}}"#;
        writeln!(file, "{jsonl}").unwrap();
        let rows = parse_qoder_file(file.path());
        assert_eq!(
            rows[0].tokens,
            TokenBreakdown {
                input: 400,
                output: 30,
                cache_read: 100,
                cache_write: 15,
                ..Default::default()
            }
        );
        assert_eq!(
            rows[1].tokens,
            TokenBreakdown {
                input: 800,
                output: 20,
                cache_read: 200,
                ..Default::default()
            }
        );
    }

    #[test]
    fn qoder_structured_fragments_use_native_measurement_once() {
        let mut file = NamedTempFile::new().unwrap();
        let jsonl = r#"{"type":"model.response.completed","request_id":"a","data":{"model":"m","output_tokens":19}}
{"type":"model.response.completed","request_id":"a","data":{"model":"m","context_usage_ratio":0.5,"input_tokens":1000,"cache_read_input_tokens":900}}
{"type":"model.response.completed","request_id":"b","data":{"model":"m","context_usage_ratio":0.2,"output_tokens":3}}"#;
        writeln!(file, "{jsonl}").unwrap();
        let rows = parse_qoder_file(file.path());
        assert_eq!(rows.len(), 2);
        assert_eq!(
            rows[0].tokens,
            TokenBreakdown {
                input: 100,
                cache_read: 900,
                output: 19,
                ..Default::default()
            }
        );
        assert_eq!(rows[1].tokens.input, 400);
    }

    #[test]
    fn qoder_separates_provider_and_inline_sidechain_windows() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("s.jsonl");
        let mut file = std::fs::File::create(&path).unwrap();
        for (i, (provider, sidechain, input)) in [
            ("openai", false, 2000),
            ("anthropic", false, 3000),
            ("openai", true, 4000),
            ("openai", true, 0),
            ("openai", false, 0),
            ("anthropic", false, 0),
        ]
        .into_iter()
        .enumerate()
        {
            writeln!(
                file,
                "{}",
                serde_json::json!({"type":"assistant","sessionId":"s","isSidechain":sidechain,
              "message":{"id":i.to_string(),"model":"m","provider":provider,
              "usage":{"context_usage_ratio":0.5,"input_tokens":input,"output_tokens":1}}})
            )
            .unwrap();
        }
        let rows = parse_qoder_file(&path);
        assert_eq!(
            rows.iter().map(|m| m.tokens.input).collect::<Vec<_>>(),
            [2000, 3000, 4000, 4000, 2000, 3000]
        );
        assert!(rows[3].parent_session_id.is_some());
        assert!(rows[4].parent_session_id.is_none());
    }

    #[test]
    fn qoder_prefers_explicit_prompt_stats_to_ratio() {
        let mut file = NamedTempFile::new().unwrap();
        let jsonl = r#"{"type":"token-stats","promptTokenCount":123}
{"type":"assistant","message":{"id":"a","role":"assistant","model":"m","content":"ok","usage":{"context_usage_ratio":0.5,"input_tokens":0}}}
{"type":"assistant","message":{"id":"b","role":"assistant","model":"m","content":"ok","usage":{"context_usage_ratio":0.2,"input_tokens":2000}}}"#;
        writeln!(file, "{jsonl}").unwrap();
        assert_eq!(parse_qoder_file(file.path())[0].tokens.input, 123);
    }

    #[test]
    fn test_parse_qoder_authoritative_usage_and_fragments() {
        let mut file = NamedTempFile::new().unwrap();
        writeln!(
            file,
            r#"{{"type":"user","uuid":"u1","sessionId":"sess-qoder-1","cwd":"/Users/alice/work/app","timestamp":"2026-11-07T10:00:00.000Z","message":{{"role":"user","content":"Implement the login handler"}}}}"#
        )
        .unwrap();
        // Multi-block streaming fragments sharing message.id = "msg_01"
        writeln!(
            file,
            r#"{{"type":"assistant","uuid":"a1-0","parentUuid":"u1","sessionId":"sess-qoder-1","cwd":"/Users/alice/work/app","timestamp":"2026-11-07T10:00:02.000Z","message":{{"id":"msg_01","type":"message","role":"assistant","model":"qwen3.8-max","stop_reason":null,"content":[{{"type":"thinking","thinking":"Let me plan the handler."}}],"usage":{{"input_tokens":1200,"output_tokens":40,"cache_read_input_tokens":800,"cache_creation_input_tokens":100,"cache_creation":{{"ephemeral_1h_input_tokens":50,"ephemeral_5m_input_tokens":50}},"request_id":"req_01"}}}}}}"#
        )
        .unwrap();
        writeln!(
            file,
            r#"{{"type":"assistant","uuid":"a1-1","parentUuid":"a1-0","sessionId":"sess-qoder-1","cwd":"/Users/alice/work/app","timestamp":"2026-11-07T10:00:05.000Z","message":{{"id":"msg_01","type":"message","role":"assistant","model":"qwen3.8-max","stop_reason":"end_turn","content":[{{"type":"text","text":"Here is the login handler implementation."}}],"usage":{{"input_tokens":1200,"output_tokens":350,"cache_read_input_tokens":800,"cache_creation_input_tokens":100,"cache_creation":{{"ephemeral_1h_input_tokens":50,"ephemeral_5m_input_tokens":50}},"thinking_tokens":60,"request_id":"req_01"}}}}}}"#
        )
        .unwrap();

        let messages = parse_qoder_file(file.path());
        assert_eq!(messages.len(), 1);
        let msg = &messages[0];
        assert_eq!(msg.client.as_ref(), "qoder");
        assert_eq!(msg.model_id.as_ref(), "qwen3.8-max");
        assert_eq!(msg.provider_id.as_ref(), "qwen");
        assert_eq!(msg.session_id.as_ref(), "sess-qoder-1");
        assert_eq!(msg.tokens.input, 1200);
        assert_eq!(msg.tokens.output, 350);
        assert_eq!(msg.tokens.cache_read, 800);
        assert_eq!(msg.tokens.cache_write, 100);
        assert_eq!(msg.tokens.cache_write_1h, 50);
        assert_eq!(msg.tokens.reasoning, 60);
        assert!(msg.is_turn_start);
        assert_eq!(msg.duration_ms, Some(5000));
        assert_eq!(msg.workspace_label.as_deref(), Some("app"));
        assert_eq!(msg.dedup_key.as_deref(), Some("qoder:msg:msg_01"));
    }

    #[test]
    fn test_parse_qoder_scrubbed_zero_usage_falls_back_to_content_estimation() {
        let mut file = NamedTempFile::new().unwrap();
        let prompt_text = "a".repeat(400); // ~100 tokens
        let thinking_text = "b".repeat(200); // ~50 reasoning tokens
        let reply_text = "c".repeat(600); // ~150 output tokens
        writeln!(
            file,
            r#"{{"type":"runtime-config","sessionId":"sess-managed","model":"claude-sonnet-4-20250514","timestamp":1762509600000}}"#
        )
        .unwrap();
        writeln!(
            file,
            r#"{{"type":"user","uuid":"u1","sessionId":"sess-managed","timestamp":"2026-11-07T10:00:00.000Z","message":{{"role":"user","content":"{prompt_text}"}}}}"#
        )
        .unwrap();
        // Managed Qoder model with scrubbed zero usage (credits only) across two fragments
        writeln!(
            file,
            r#"{{"type":"assistant","uuid":"a1-0","sessionId":"sess-managed","timestamp":"2026-11-07T10:00:01.000Z","message":{{"id":"msg_scrubbed","role":"assistant","model":"claude-sonnet-4-20250514","stop_reason":null,"content":[{{"type":"thinking","thinking":"{thinking_text}"}}],"usage":{{"input_tokens":0,"output_tokens":0,"cache_read_input_tokens":0,"cache_creation_input_tokens":0,"credits":1.25,"billable":true,"context_usage_ratio":0.12}}}}}}"#
        )
        .unwrap();
        writeln!(
            file,
            r#"{{"type":"assistant","uuid":"a1-1","sessionId":"sess-managed","timestamp":"2026-11-07T10:00:03.000Z","message":{{"id":"msg_scrubbed","role":"assistant","model":"claude-sonnet-4-20250514","stop_reason":"end_turn","content":[{{"type":"text","text":"{reply_text}"}}],"usage":{{"input_tokens":0,"output_tokens":0,"cache_read_input_tokens":0,"cache_creation_input_tokens":0,"credits":1.25,"billable":true,"context_usage_ratio":0.12}}}}}}"#
        )
        .unwrap();

        let messages = parse_qoder_file(file.path());
        assert_eq!(messages.len(), 1);
        let msg = &messages[0];
        assert_eq!(msg.provider_id.as_ref(), "anthropic");
        assert_eq!(msg.tokens.input, 100);
        assert_eq!(msg.tokens.output, 150);
        assert_eq!(msg.tokens.reasoning, 50);
        assert_eq!(msg.dedup_key.as_deref(), Some("qoder:msg:msg_scrubbed"));
    }

    #[test]
    fn test_parse_qoder_subagent_meta_and_skip_journal() {
        let dir = TempDir::new().unwrap();
        let subagents_dir = dir
            .path()
            .join(".qoder-cn/projects/my-repo/sess-main/subagents");
        std::fs::create_dir_all(&subagents_dir).unwrap();

        let journal_path = subagents_dir.join("journal.jsonl");
        std::fs::write(
            &journal_path,
            r#"{"type":"assistant","message":{"id":"j1","model":"qwen3-max","usage":{"input_tokens":999,"output_tokens":999}}}"#,
        )
        .unwrap();
        assert!(parse_qoder_file(&journal_path).is_empty());

        let meta_path = subagents_dir.join("agent-abc123.meta.json");
        std::fs::write(&meta_path, r#"{"agentType":"code-reviewer"}"#).unwrap();

        let agent_path = subagents_dir.join("agent-abc123.jsonl");
        std::fs::write(
            &agent_path,
            r#"{"type":"assistant","isSidechain":true,"sessionId":"sess-main","agentId":"abc123","timestamp":"2026-11-07T11:00:00.000Z","message":{"id":"msg_sub_1","model":"deepseek/chat/deepseek-v3","usage":{"input_tokens":500,"output_tokens":200}}}"#,
        )
        .unwrap();

        let messages = parse_qoder_file(&agent_path);
        assert_eq!(messages.len(), 1);
        let msg = &messages[0];
        assert_eq!(msg.agent.as_deref(), Some("Code Reviewer"));
        assert_eq!(msg.parent_session_id.as_deref(), Some("sess-main"));
        assert_eq!(msg.session_id.as_ref(), "sess-main:agent:abc123");
        assert_eq!(msg.provider_id.as_ref(), "deepseek");
        assert_eq!(msg.model_id.as_ref(), "deepseek-v3");
        assert_eq!(msg.workspace_key.as_deref(), Some("my-repo"));
        assert_eq!(msg.workspace_label.as_deref(), Some("my-repo"));
        assert_eq!(
            msg.pricing_model_id.as_deref(),
            Some("deepseek/chat/deepseek-v3")
        );
    }

    #[test]
    fn test_workspace_key_from_qoder_path_variations() {
        // Standard session under projects
        assert_eq!(
            workspace_key_from_qoder_path(Path::new(
                "/home/user/.qoder/projects/my-repo/sess-1.jsonl"
            )),
            Some("my-repo".to_string())
        );
        // Subagent under projects/<project>/<session>/subagents/
        assert_eq!(
            workspace_key_from_qoder_path(Path::new(
                "/home/user/.qoder/projects/my-repo/sess-main/subagents/agent-abc123.jsonl"
            )),
            Some("my-repo".to_string())
        );
        // Subagent under projects/<project>/sessions/<session>/subagents/ (intermediate dir)
        assert_eq!(
            workspace_key_from_qoder_path(Path::new(
                "/home/user/.qoder/projects/my-repo/sessions/sess-main/subagents/agent-abc123.jsonl"
            )),
            Some("my-repo".to_string())
        );
        // Subagent with deep workflow nesting under projects
        assert_eq!(
            workspace_key_from_qoder_path(Path::new(
                "/home/user/.qoder-cn/projects/my-repo/sess-main/subagents/workflows/wf-1/agent-abc123.jsonl"
            )),
            Some("my-repo".to_string())
        );
        // Direct orphan session file under projects/ has no project workspace
        assert_eq!(
            workspace_key_from_qoder_path(Path::new("/home/user/.qoder/projects/orphan.jsonl")),
            None
        );
        // Subagent outside of projects root: walks up past subagents and session dir to project
        assert_eq!(
            workspace_key_from_qoder_path(Path::new(
                "/var/workspaces/my-repo/sess-1/subagents/agent-abc123.jsonl"
            )),
            Some("my-repo".to_string())
        );
        // Deep workflow subagent outside of projects root
        assert_eq!(
            workspace_key_from_qoder_path(Path::new(
                "/var/workspaces/my-repo/sess-1/subagents/workflows/wf-1/agent-abc123.jsonl"
            )),
            Some("my-repo".to_string())
        );
        // Bare subagent without parent project: filtered out to avoid labeling workspace as "subagents"
        assert_eq!(
            workspace_key_from_qoder_path(Path::new("subagents/agent-abc123.jsonl")),
            None
        );
    }

    #[test]
    fn test_parse_qoder_model_source_does_not_override_provider() {
        let mut file = NamedTempFile::new().unwrap();
        writeln!(
            file,
            r#"{{"type":"assistant","sessionId":"sess-1","modelSource":"managed","message":{{"id":"msg_1","model":"deepseek-v3","usage":{{"input_tokens":100,"output_tokens":50}}}}}}"#
        )
        .unwrap();

        let messages = parse_qoder_file(file.path());
        assert_eq!(messages.len(), 1);
        let msg = &messages[0];
        // Without modelSource acting as explicit provider, "deepseek-v3" infers "deepseek"
        assert_eq!(msg.provider_id.as_ref(), "deepseek");
    }

    #[test]
    fn test_parse_qoder_client_qualified_models_infer_vendor_provider() {
        let mut file = NamedTempFile::new().unwrap();
        writeln!(
            file,
            r#"{{"type":"assistant","sessionId":"sess-1","message":{{"id":"msg_1","model":"qoder/claude-sonnet-4-6","usage":{{"input_tokens":100,"output_tokens":50}}}}}}"#
        )
        .unwrap();
        writeln!(
            file,
            r#"{{"type":"assistant","sessionId":"sess-1","message":{{"id":"msg_2","model":"qoder-cn/deepseek-v3","usage":{{"input_tokens":200,"output_tokens":75}}}}}}"#
        )
        .unwrap();

        let messages = parse_qoder_file(file.path());
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0].model_id.as_ref(), "claude-sonnet-4-6");
        assert_eq!(messages[0].provider_id.as_ref(), "anthropic");
        assert_eq!(
            messages[0].pricing_model_id.as_deref(),
            Some("qoder/claude-sonnet-4-6")
        );
        assert_eq!(messages[1].model_id.as_ref(), "deepseek-v3");
        assert_eq!(messages[1].provider_id.as_ref(), "deepseek");
        assert_eq!(
            messages[1].pricing_model_id.as_deref(),
            Some("qoder-cn/deepseek-v3")
        );
    }

    #[test]
    fn test_parse_qoder_auto_model_resolved_via_business_model_key_and_runtime_config() {
        let mut file = NamedTempFile::new().unwrap();
        // Session starting with runtime-config = gfmodel
        writeln!(
            file,
            r#"{{"type":"workspace-directories","sessionId":"sess-auto-1","directories":["/work/demo"]}}"#
        )
        .unwrap();
        writeln!(
            file,
            r#"{{"type":"runtime-config","sessionId":"sess-auto-1","model":"gfmodel","timestamp":1794041573406}}"#
        )
        .unwrap();
        // First user turn with businessModelKey = "gfmodel"
        writeln!(
            file,
            r#"{{"type":"user","uuid":"u1","sessionId":"sess-auto-1","timestamp":"2026-11-07T08:56:16.000Z","businessModelKey":"gfmodel","version":"1.1.84","message":{{"role":"user","content":"Run tests"}}}}"#
        )
        .unwrap();
        // Assistant multi-block fragments sharing message.id and carrying generic model "auto"
        writeln!(
            file,
            r#"{{"type":"assistant","uuid":"a1-0","sessionId":"sess-auto-1","timestamp":"2026-11-07T08:56:20.000Z","version":"1.1.84","message":{{"id":"msg_auto_1","role":"assistant","model":"auto","content":[{{"type":"thinking","thinking":"Planning test run"}}]}}}}"#
        )
        .unwrap();
        writeln!(
            file,
            r#"{{"type":"assistant","uuid":"a1-1","sessionId":"sess-auto-1","timestamp":"2026-11-07T08:56:22.000Z","version":"1.1.84","message":{{"id":"msg_auto_1","role":"assistant","model":"auto","content":[{{"type":"tool_use","id":"call_1","name":"Bash","input":{{"command":"cargo test"}}}}],"usage":{{"input_tokens":28000,"output_tokens":270,"cache_read_input_tokens":9000,"cache_creation_input_tokens":0}}}}}}"#
        )
        .unwrap();
        // Follow-up tool result turn without businessModelKey
        writeln!(
            file,
            r#"{{"type":"user","uuid":"u2","sessionId":"sess-auto-1","timestamp":"2026-11-07T08:56:25.000Z","version":"1.1.84","message":{{"role":"user","content":[{{"type":"tool_result","tool_use_id":"call_1","content":"test result ok"}}]}}}}"#
        )
        .unwrap();
        // Second assistant turn with model "auto", should still resolve to gfmodel
        writeln!(
            file,
            r#"{{"type":"assistant","uuid":"a2","sessionId":"sess-auto-1","timestamp":"2026-11-07T08:56:28.000Z","version":"1.1.84","message":{{"id":"msg_auto_2","role":"assistant","model":"auto","content":[{{"type":"text","text":"All tests passed!"}}],"usage":{{"input_tokens":32000,"output_tokens":150,"cache_read_input_tokens":12000,"cache_creation_input_tokens":0}}}}}}"#
        )
        .unwrap();

        let messages = parse_qoder_file(file.path());
        assert_eq!(messages.len(), 2);

        // Turn 1
        assert_eq!(messages[0].model_id.as_ref(), "gfmodel");
        assert_eq!(messages[0].provider_id.as_ref(), "zai");
        assert_eq!(messages[0].pricing_model_id.as_deref(), None);
        assert_eq!(messages[0].tokens.input, 28000);
        assert_eq!(messages[0].tokens.output, 270);
        assert_eq!(messages[0].tokens.cache_read, 9000);

        // Turn 2
        assert_eq!(messages[1].model_id.as_ref(), "gfmodel");
        assert_eq!(messages[1].provider_id.as_ref(), "zai");
        assert_eq!(messages[1].pricing_model_id.as_deref(), None);
        assert_eq!(messages[1].tokens.input, 32000);
        assert_eq!(messages[1].tokens.output, 150);
        assert_eq!(messages[1].tokens.cache_read, 12000);
    }

    #[test]
    fn test_parse_qoder_usage_counters_do_not_overflow() {
        let mut file = NamedTempFile::new().unwrap();
        writeln!(
            file,
            r#"{{"type":"assistant","sessionId":"sess-max","message":{{"id":"msg_openai","model":"deepseek-v3","usage":{{"input_tokens":9223372036854775807,"output_tokens":9223372036854775807}}}}}}"#
        )
        .unwrap();
        writeln!(
            file,
            r#"{{"type":"assistant","sessionId":"sess-max","message":{{"id":"msg_gemini","model":"qwen3-max","usage":{{"promptTokenCount":9223372036854775807,"candidatesTokenCount":9223372036854775807,"thoughtsTokenCount":9223372036854775807,"cachedContentTokenCount":9223372036854775807}}}}}}"#
        )
        .unwrap();

        let messages = parse_qoder_file(file.path());
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0].tokens.input, i64::MAX);
        assert_eq!(messages[0].tokens.output, i64::MAX);
        assert_eq!(messages[1].tokens.input, 0);
        assert_eq!(messages[1].tokens.output, i64::MAX);
        assert_eq!(messages[1].tokens.cache_read, i64::MAX);
        assert_eq!(messages[1].tokens.reasoning, i64::MAX);
    }

    #[test]
    fn test_parse_qoder_absent_usage_field_and_missing_version_lines() {
        let mut file = NamedTempFile::new().unwrap();
        let prompt_text = "p".repeat(400); // ~100 tokens
        let thinking_text = "t".repeat(200); // ~50 reasoning tokens
        let reply_text = "r".repeat(600); // ~150 output tokens

        // Lines without version field (workspace-directories, runtime-config, ai-title, last-prompt)
        writeln!(
            file,
            r#"{{"type":"workspace-directories","sessionId":"sess-v115","directories":["C:\\Users\\alice\\work"]}}"#
        )
        .unwrap();
        writeln!(
            file,
            r#"{{"type":"runtime-config","sessionId":"sess-v115","model":"qmodel_preview","timestamp":1784988512000}}"#
        )
        .unwrap();
        writeln!(
            file,
            r#"{{"type":"ai-title","sessionId":"sess-v115","aiTitle":"Refactor handler"}}"#
        )
        .unwrap();
        // User turn (version 1.1.5, usage absent)
        writeln!(
            file,
            r#"{{"type":"user","uuid":"u1","sessionId":"sess-v115","version":"1.1.5","timestamp":"2026-07-25T14:10:00.000Z","message":{{"role":"user","content":"{prompt_text}"}}}}"#
        )
        .unwrap();
        // Assistant multi-block fragments without any usage field at all
        writeln!(
            file,
            r#"{{"type":"assistant","uuid":"a1-0","sessionId":"sess-v115","version":"1.1.5","timestamp":"2026-07-25T14:10:02.000Z","message":{{"id":"msg_no_usage","type":"message","role":"assistant","model":"qmodel_preview","content":[{{"type":"thinking","thinking":"{thinking_text}"}}]}}}}"#
        )
        .unwrap();
        writeln!(
            file,
            r#"{{"type":"assistant","uuid":"a1-1","sessionId":"sess-v115","version":"1.1.5","timestamp":"2026-07-25T14:10:04.000Z","message":{{"id":"msg_no_usage","type":"message","role":"assistant","model":"qmodel_preview","content":[{{"type":"text","text":"{reply_text}"}}]}}}}"#
        )
        .unwrap();
        writeln!(
            file,
            r#"{{"type":"last-prompt","sessionId":"sess-v115","lastPrompt":"{prompt_text}"}}"#
        )
        .unwrap();

        let messages = parse_qoder_file(file.path());
        assert_eq!(messages.len(), 1);
        let msg = &messages[0];
        assert_eq!(msg.model_id.as_ref(), "qmodel_preview");
        assert_eq!(msg.provider_id.as_ref(), "qwen");
        assert_eq!(msg.pricing_model_id.as_deref(), None);
        assert_eq!(msg.tokens.input, 100);
        assert_eq!(msg.tokens.output, 150);
        assert_eq!(msg.tokens.reasoning, 50);
        assert_eq!(msg.tokens.cache_read, 0);
        assert_eq!(msg.dedup_key.as_deref(), Some("qoder:msg:msg_no_usage"));
    }

    #[test]
    fn test_parse_qoder_dynamic_runtime_config_change_between_turns() {
        let mut file = NamedTempFile::new().unwrap();
        // Turn 1: runtime-config = gfmodel, user businessModelKey = gfmodel
        writeln!(
            file,
            r#"{{"type":"runtime-config","sessionId":"sess-dyn","model":"gfmodel","timestamp":1000}}"#
        )
        .unwrap();
        writeln!(
            file,
            r#"{{"type":"user","uuid":"u1","sessionId":"sess-dyn","businessModelKey":"gfmodel","timestamp":"2026-11-07T08:00:00.000Z","message":{{"role":"user","content":"Turn 1"}}}}"#
        )
        .unwrap();
        writeln!(
            file,
            r#"{{"type":"assistant","uuid":"a1","sessionId":"sess-dyn","timestamp":"2026-11-07T08:00:05.000Z","message":{{"id":"msg_1","role":"assistant","model":"auto","content":[{{"type":"text","text":"reply 1"}}],"usage":{{"input_tokens":100,"output_tokens":50}}}}}}"#
        )
        .unwrap();

        // User changes model to dfmodel in IDE dropdown (emits runtime-config)
        writeln!(
            file,
            r#"{{"type":"runtime-config","sessionId":"sess-dyn","model":"dfmodel","timestamp":2000}}"#
        )
        .unwrap();

        // Turn 2: user follow-up prompt without businessModelKey
        writeln!(
            file,
            r#"{{"type":"user","uuid":"u2","sessionId":"sess-dyn","timestamp":"2026-11-07T08:01:00.000Z","message":{{"role":"user","content":"Turn 2"}}}}"#
        )
        .unwrap();
        writeln!(
            file,
            r#"{{"type":"assistant","uuid":"a2","sessionId":"sess-dyn","timestamp":"2026-11-07T08:01:05.000Z","message":{{"id":"msg_2","role":"assistant","model":"auto","content":[{{"type":"text","text":"reply 2"}}],"usage":{{"input_tokens":200,"output_tokens":80}}}}}}"#
        )
        .unwrap();

        let msgs = parse_qoder_file(file.path());
        assert_eq!(msgs.len(), 2);
        assert_eq!(msgs[0].model_id.as_ref(), "gfmodel");
        assert_eq!(msgs[0].pricing_model_id.as_deref(), None);
        assert_eq!(msgs[1].model_id.as_ref(), "dfmodel");
        assert_eq!(msgs[1].pricing_model_id.as_deref(), None);
    }

    #[test]
    fn test_qoder_migration_ledger_status_and_product_filtering() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("sessionMigration.sqlite");
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute_batch(
            r#"
            CREATE TABLE migration_ledger (
                source_product TEXT NOT NULL,
                source_ref TEXT NOT NULL,
                target_session_id TEXT NOT NULL,
                target_jsonl_path TEXT NOT NULL,
                imported_at INTEGER NOT NULL,
                status TEXT NOT NULL,
                emitted_line_count INTEGER NOT NULL DEFAULT 0
            );
            "#,
        )
        .unwrap();
        // Imported external clients: included
        conn.execute(
            "INSERT INTO migration_ledger VALUES ('codex', 'r1', 'sess-codex', '/p/sess-codex.jsonl', 1795478400000, 'imported', 4)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO migration_ledger VALUES ('kiroIde', 'r2', 'sess-kiro', '/p/sess-kiro.jsonl', 1795478400, 'imported', 2)",
            [],
        )
        .unwrap();
        // Crash-after-write partial with populated path + line count: included
        conn.execute(
            "INSERT INTO migration_ledger VALUES ('workbuddy', 'r3', 'sess-partial-ok', '/p/sess-partial-ok.jsonl', 1795478400000, 'partial', 3)",
            [],
        )
        .unwrap();
        // Empty partial placeholder, rejected, emptyHistory, and Quest (non-external): excluded
        conn.execute(
            "INSERT INTO migration_ledger VALUES ('codex', 'r4', 'sess-partial-empty', '', 1795478400000, 'partial', 0)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO migration_ledger VALUES ('codex', 'r5', 'sess-rejected', '/p/sess-rejected.jsonl', 1795478400000, 'rejected', 5)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO migration_ledger VALUES ('codex', 'r6', 'sess-empty', '', 1795478400000, 'emptyHistory', 0)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO migration_ledger VALUES ('quest', 'r7', 'sess-quest', '/p/sess-quest.jsonl', 1795478400000, 'imported', 6)",
            [],
        )
        .unwrap();
        drop(conn);

        let ledger = QoderMigrationLedger::load(&[db_path]);
        assert_eq!(
            ledger.lookup_by_session_id("sess-codex"),
            Some(&QoderMigrationImport {
                imported_at_ms: 1_795_478_400_000,
                emitted_line_count: 4,
                is_final_imported: true,
            })
        );
        // Seconds timestamp normalized to milliseconds.
        assert_eq!(
            ledger
                .lookup_by_session_id("sess-kiro")
                .map(|r| r.imported_at_ms),
            Some(1_795_478_400_000)
        );
        assert!(ledger.lookup_by_session_id("sess-partial-ok").is_some());
        assert!(ledger.lookup_by_session_id("sess-partial-empty").is_none());
        assert!(ledger.lookup_by_session_id("sess-rejected").is_none());
        assert!(ledger.lookup_by_session_id("sess-empty").is_none());
        assert!(ledger.lookup_by_session_id("sess-quest").is_none());
    }

    #[test]
    fn test_qoder_imported_prefix_compact_summary_and_usage_boundary() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("sessionMigration.sqlite");
        let transcript = dir.path().join("renamed-file.jsonl");
        let imported_at_ms: i64 = 1_795_478_400_000;

        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute_batch(
            r#"
            CREATE TABLE migration_ledger (
                source_product TEXT NOT NULL,
                source_ref TEXT NOT NULL,
                target_session_id TEXT NOT NULL,
                target_jsonl_path TEXT NOT NULL,
                imported_at INTEGER NOT NULL,
                status TEXT NOT NULL,
                emitted_line_count INTEGER NOT NULL DEFAULT 0
            );
            "#,
        )
        .unwrap();
        // 5 emitted message lines: compact_boundary (1) + compact user (2) + compact active-leaf (3)
        // + imported user (4) + imported assistant (5).
        conn.execute(
            "INSERT INTO migration_ledger VALUES ('codex', 'c1', 'sess-compact', '', ?1, 'imported', 5)",
            rusqlite::params![imported_at_ms],
        )
        .unwrap();
        drop(conn);

        std::fs::write(
            &transcript,
            concat!(
                r#"{"type":"workspace-directories","sessionId":"sess-compact","directories":["/work/app"]}"#, "\n",
                r#"{"type":"runtime-config","sessionId":"sess-compact","model":"auto","timestamp":1795082400000}"#, "\n",
                r#"{"type":"system","subtype":"compact_boundary","uuid":"cb-1","sessionId":"sess-compact","timestamp":"2026-11-20T09:00:00.000Z","content":"Conversation compacted"}"#, "\n",
                r#"{"type":"user","uuid":"cu-1","parentUuid":"cb-1","sessionId":"sess-compact","isCompactSummary":true,"timestamp":"2026-11-20T09:00:00.000Z","message":{"role":"user","content":[{"type":"text","text":"summary"}]}}"#, "\n",
                r#"{"type":"active-leaf","leafUuid":"cu-1","explicit":false,"compactBoundaryUuid":"cb-1","sessionId":"sess-compact"}"#, "\n",
                r#"{"type":"user","uuid":"u-imp","sessionId":"sess-compact","timestamp":"2026-11-20T10:00:00.000Z","message":{"role":"user","content":"imported question"}}"#, "\n",
                r#"{"type":"assistant","uuid":"a-imp","sessionId":"sess-compact","timestamp":"2026-11-20T10:00:05.000Z","message":{"id":"msg_imp","role":"assistant","model":"gpt-5.3-codex","content":[{"type":"text","text":"imported answer"}]}}"#, "\n",
                r#"{"type":"active-leaf","leafUuid":"a-imp","explicit":false,"sessionId":"sess-compact"}"#, "\n",
                // Native Qoder turn appended after import with scrubbed zero-usage object (still has `usage` field)
                r#"{"type":"user","uuid":"u-nat","sessionId":"sess-compact","timestamp":"2026-11-25T10:00:00.000Z","message":{"role":"user","content":"native question"}}"#, "\n",
                r#"{"type":"assistant","uuid":"a-nat","sessionId":"sess-compact","timestamp":"2026-11-25T10:00:02.000Z","message":{"id":"msg_nat","role":"assistant","model":"auto","content":[{"type":"text","text":"native reply"}],"usage":{"input_tokens":0,"output_tokens":0,"credits":0.2,"billable":true}}}"#, "\n"
            ),
        )
        .unwrap();

        let ledger = QoderMigrationLedger::load(&[db_path]);
        let msgs = parse_qoder_file_with_migration_ledger(&transcript, &ledger);
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].dedup_key.as_deref(), Some("qoder:msg:msg_nat"));
        // Imported assistant model ("gpt-5.3-codex") must not bleed into native "auto" turn.
        assert_eq!(msgs[0].model_id.as_ref(), "auto");
        assert_eq!(msgs[0].provider_id.as_ref(), "qoder");
        assert_eq!(msgs[0].duration_ms, Some(2000));
    }

    #[test]
    fn test_qoder_migration_edge_cases_null_usage_status_schema_fragments_subagent_and_paths() {
        let dir = TempDir::new().unwrap();
        let imported_at_ms: i64 = 1_795_564_800_000; // 2026-11-25T00:00:00Z

        // 1. Ledger with `status` column but WITHOUT `emitted_line_count` must honor `status='rejected'`.
        let status_only_db = dir.path().join("status-only.sqlite");
        let conn = rusqlite::Connection::open(&status_only_db).unwrap();
        conn.execute_batch(
            r#"
            CREATE TABLE migration_ledger (
                source_product TEXT NOT NULL,
                source_ref TEXT NOT NULL,
                target_session_id TEXT NOT NULL,
                target_jsonl_path TEXT NOT NULL,
                imported_at INTEGER NOT NULL,
                status TEXT NOT NULL
            );
            "#,
        )
        .unwrap();
        conn.execute(
            "INSERT INTO migration_ledger VALUES ('codex', 'rej', 'sess-rej', '', ?1, 'rejected')",
            rusqlite::params![imported_at_ms],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO migration_ledger VALUES ('codex', 'ok', 'sess-ok', '', ?1, 'imported')",
            rusqlite::params![imported_at_ms],
        )
        .unwrap();
        drop(conn);

        let status_ledger = QoderMigrationLedger::load(&[status_only_db]);
        assert!(status_ledger.is_complete());
        assert!(status_ledger.lookup_by_session_id("sess-rej").is_none());
        assert!(status_ledger.lookup_by_session_id("sess-ok").is_some());

        // 2. Imported prefix with `"usage": null` AND multi-fragment assistant where fragment 2
        // lacks a timestamp must stay suppressed without prematurely exiting the prefix.
        let frag_path = dir.path().join("sess-ok.jsonl");
        std::fs::write(
            &frag_path,
            concat!(
                r#"{"type":"user","uuid":"u1","sessionId":"sess-ok","timestamp":"2026-11-20T10:00:00.000Z","message":{"role":"user","content":"historical prompt"}}"#, "\n",
                r#"{"type":"assistant","uuid":"a1-0","sessionId":"sess-ok","timestamp":"2026-11-20T10:00:01.000Z","message":{"id":"msg_frag","role":"assistant","model":"auto","usage":null,"content":[{"type":"thinking","thinking":"step 1"}]}}"#, "\n",
                r#"{"type":"assistant","uuid":"a1-1","sessionId":"sess-ok","message":{"id":"msg_frag","role":"assistant","model":"auto","usage":null,"content":[{"type":"text","text":"step 2 no ts"}]}}"#, "\n",
                r#"{"type":"assistant","uuid":"a2","sessionId":"sess-ok","timestamp":"2026-11-20T10:00:02.000Z","message":{"id":"msg_hist_2","role":"assistant","model":"auto","content":[{"type":"text","text":"historical 2"}]}}"#, "\n",
                r#"{"type":"user","uuid":"u-nat","sessionId":"sess-ok","timestamp":"2026-11-25T10:00:00.000Z","message":{"role":"user","content":"native follow-up"}}"#, "\n",
                r#"{"type":"assistant","uuid":"a-nat","sessionId":"sess-ok","timestamp":"2026-11-25T10:00:03.000Z","message":{"id":"msg_nat","role":"assistant","model":"qwen3.8-max","content":[{"type":"text","text":"native reply"}],"usage":{"input_tokens":50,"output_tokens":10}}}"#, "\n"
            ),
        )
        .unwrap();
        let frag_msgs = parse_qoder_file_with_migration_ledger(&frag_path, &status_ledger);
        assert_eq!(frag_msgs.len(), 1);
        assert_eq!(frag_msgs[0].dedup_key.as_deref(), Some("qoder:msg:msg_nat"));

        // 3. Root-level `agent-*.jsonl` subagent (outside `subagents/` dir) carrying parent's
        // imported `sessionId` and no usage must NOT be swallowed by parent's ledger entry.
        let root_agent = dir.path().join("agent-helper.jsonl");
        std::fs::write(
            &root_agent,
            concat!(
                r#"{"type":"user","uuid":"su1","sessionId":"sess-ok","isSidechain":true,"agentId":"helper","timestamp":"2026-11-20T10:00:00.000Z","message":{"role":"user","content":"check"}}"#, "\n",
                r#"{"type":"assistant","uuid":"sa1","sessionId":"sess-ok","isSidechain":true,"agentId":"helper","timestamp":"2026-11-20T10:00:02.000Z","message":{"id":"msg_sub","role":"assistant","model":"qwen3.8-max","content":[{"type":"text","text":"done"}]}}"#, "\n"
            ),
        )
        .unwrap();
        let sub_msgs = parse_qoder_file_with_migration_ledger(&root_agent, &status_ledger);
        assert_eq!(sub_msgs.len(), 1);
        assert_eq!(sub_msgs[0].session_id.as_ref(), "sess-ok:agent:helper");

        // 4. Non-`agent-*` sidechain file whose header carries the parent's imported `sessionId`
        // (matching only via session-ID fallback) must cancel that fallback once row-level
        // `isSidechain` metadata appears.
        let header_sidechain = dir.path().join("helper-sidechain.jsonl");
        std::fs::write(
            &header_sidechain,
            concat!(
                r#"{"type":"workspace-directories","sessionId":"sess-ok","directories":["/work/app"]}"#, "\n",
                r#"{"type":"user","uuid":"hsu1","sessionId":"sess-ok","isSidechain":true,"agentId":"reviewer","timestamp":"2026-11-20T10:00:00.000Z","message":{"role":"user","content":"review"}}"#, "\n",
                r#"{"type":"assistant","uuid":"hsa1","sessionId":"sess-ok","isSidechain":true,"agentId":"reviewer","timestamp":"2026-11-20T10:00:02.000Z","message":{"id":"msg_hs","role":"assistant","model":"qwen3.8-max","content":[{"type":"text","text":"looks good"}]}}"#, "\n"
            ),
        )
        .unwrap();
        let header_sub_msgs =
            parse_qoder_file_with_migration_ledger(&header_sidechain, &status_ledger);
        assert_eq!(header_sub_msgs.len(), 1);
        assert_eq!(
            header_sub_msgs[0].session_id.as_ref(),
            "sess-ok:agent:reviewer"
        );

        // 5. Usage-triggered early prefix exit (within emitted_line_count AND before imported_at):
        // `message.usage: null` paired with top-level non-null `usage` exits the imported prefix
        // on its own without requiring a preceding native user turn.
        let mut usage_exit_ledger = QoderMigrationLedger::default();
        usage_exit_ledger.record_row(
            Some("codex"),
            Some("sess-usage-exit"),
            None,
            imported_at_ms,
            Some("imported"),
            10,
        );
        let usage_exit_path = dir.path().join("sess-usage-exit.jsonl");
        std::fs::write(
            &usage_exit_path,
            concat!(
                r#"{"type":"user","uuid":"ue-u1","sessionId":"sess-usage-exit","timestamp":"2026-11-20T10:00:00.000Z","message":{"role":"user","content":"imported prompt"}}"#, "\n",
                r#"{"type":"assistant","uuid":"ue-a1","sessionId":"sess-usage-exit","timestamp":"2026-11-20T10:00:01.000Z","message":{"id":"msg_ue_imp","role":"assistant","model":"auto","content":[{"type":"text","text":"imported"}]}}"#, "\n",
                r#"{"type":"assistant","uuid":"ue-a2","sessionId":"sess-usage-exit","timestamp":"2026-11-20T10:00:02.000Z","usage":{"input_tokens":80,"output_tokens":20},"message":{"id":"msg_ue_top","role":"assistant","model":"qwen3.8-max","usage":null,"content":[{"type":"text","text":"top-level usage exits prefix"}]}}"#, "\n",
                r#"{"type":"assistant","uuid":"ue-a3","sessionId":"sess-usage-exit","timestamp":"2026-11-20T10:00:03.000Z","message":{"id":"msg_ue_after","role":"assistant","model":"qwen3.8-max","content":[{"type":"text","text":"native after exit"}]}}"#, "\n"
            ),
        )
        .unwrap();
        let usage_exit_msgs =
            parse_qoder_file_with_migration_ledger(&usage_exit_path, &usage_exit_ledger);
        assert_eq!(usage_exit_msgs.len(), 2);
        assert_eq!(
            usage_exit_msgs[0].dedup_key.as_deref(),
            Some("qoder:msg:msg_ue_top")
        );
        assert_eq!(usage_exit_msgs[0].tokens.input, 80);
        assert_eq!(
            usage_exit_msgs[1].dedup_key.as_deref(),
            Some("qoder:msg:msg_ue_after")
        );

        // 6. Positive emitted_line_count acts as an exact boundary: a native missing-usage turn
        // appended after emitted_line_count is counted even if its timestamp precedes imported_at.
        let mut exact_count_ledger = QoderMigrationLedger::default();
        exact_count_ledger.record_row(
            Some("codex"),
            Some("sess-exact-count"),
            None,
            imported_at_ms,
            Some("imported"),
            2,
        );
        let exact_count_path = dir.path().join("sess-exact-count.jsonl");
        std::fs::write(
            &exact_count_path,
            concat!(
                r#"{"type":"user","uuid":"ec-u1","sessionId":"sess-exact-count","timestamp":"2026-11-20T10:00:00.000Z","message":{"role":"user","content":"imported"}}"#, "\n",
                r#"{"type":"assistant","uuid":"ec-a1","sessionId":"sess-exact-count","timestamp":"2026-11-20T10:00:01.000Z","message":{"id":"msg_ec_imp","role":"assistant","model":"auto","content":[{"type":"text","text":"imported"}]}}"#, "\n",
                r#"{"type":"user","uuid":"ec-u2","sessionId":"sess-exact-count","timestamp":"2026-11-24T23:59:00.000Z","message":{"role":"user","content":"native after count despite clock skew"}}"#, "\n",
                r#"{"type":"assistant","uuid":"ec-a2","sessionId":"sess-exact-count","timestamp":"2026-11-24T23:59:05.000Z","message":{"id":"msg_ec_nat","role":"assistant","model":"qwen3.8-max","content":[{"type":"text","text":"native reply"}]}}"#, "\n"
            ),
        )
        .unwrap();
        let exact_count_msgs =
            parse_qoder_file_with_migration_ledger(&exact_count_path, &exact_count_ledger);
        assert_eq!(exact_count_msgs.len(), 1);
        assert_eq!(
            exact_count_msgs[0].dedup_key.as_deref(),
            Some("qoder:msg:msg_ec_nat")
        );

        // 7. Direct path-normalization check: Windows `\\?\` prefix + backslashes match
        // without relying on `target_session_id`.
        let mut path_ledger = QoderMigrationLedger::default();
        path_ledger.record_row(
            Some("codex"),
            Some("unrelated-ledger-sid"),
            Some(r"\\?\C:\Users\alice\.qoder\projects\demo\file.jsonl"),
            imported_at_ms,
            Some("imported"),
            2,
        );
        assert_eq!(
            normalize_migration_path_key(r"\\?\C:\Users\alice\.qoder\projects\demo\file.jsonl"),
            normalize_migration_path_key("C:/Users/alice/.qoder/projects/demo/file.jsonl")
        );
        assert!(path_ledger
            .lookup_for_path(
                Path::new("C:/Users/alice/.qoder/projects/demo/file.jsonl"),
                "unrelated-stem",
            )
            .is_some());
    }

    #[test]
    fn test_qoder_imported_prefix_all_zero_usage_does_not_exit_prefix() {
        // A scrubbed all-zero usage object (the shape Qoder's own emitter
        // writes for un-metered turns) carries no real usage. It must not
        // exit the imported prefix, or the row itself and every row after it
        // would be estimated from the accumulated imported content chars.
        let dir = TempDir::new().unwrap();
        let imported_at_ms: i64 = 1_795_564_800_000; // 2026-11-25T00:00:00Z

        let mut ledger = QoderMigrationLedger::default();
        ledger.record_row(
            Some("codex"),
            Some("sess-zero-usage"),
            None,
            imported_at_ms,
            Some("imported"),
            4,
        );

        let path = dir.path().join("sess-zero-usage.jsonl");
        std::fs::write(
            &path,
            concat!(
                r#"{"type":"user","uuid":"zu1","sessionId":"sess-zero-usage","timestamp":"2026-11-20T10:00:00.000Z","message":{"role":"user","content":"imported prompt"}}"#, "\n",
                r#"{"type":"assistant","uuid":"za1","sessionId":"sess-zero-usage","timestamp":"2026-11-20T10:00:01.000Z","message":{"id":"msg_z_imp1","role":"assistant","model":"auto","content":[{"type":"text","text":"imported 1"}]}}"#, "\n",
                r#"{"type":"assistant","uuid":"za2","sessionId":"sess-zero-usage","timestamp":"2026-11-20T10:00:02.000Z","message":{"id":"msg_z_imp2","role":"assistant","model":"auto","content":[{"type":"text","text":"scrubbed mid-prefix"}],"usage":{"input_tokens":0,"output_tokens":0,"credits":1.25,"billable":true}}}"#, "\n",
                r#"{"type":"assistant","uuid":"za3","sessionId":"sess-zero-usage","timestamp":"2026-11-20T10:00:03.000Z","message":{"id":"msg_z_imp3","role":"assistant","model":"auto","content":[{"type":"text","text":"imported after scrubbed"}]}}"#, "\n",
                r#"{"type":"user","uuid":"zn1","sessionId":"sess-zero-usage","timestamp":"2026-11-25T10:00:00.000Z","message":{"role":"user","content":"native question"}}"#, "\n",
                r#"{"type":"assistant","uuid":"zn2","sessionId":"sess-zero-usage","timestamp":"2026-11-25T10:00:02.000Z","message":{"id":"msg_z_nat","role":"assistant","model":"qwen3.8-max","content":[{"type":"text","text":"native reply"}],"usage":{"input_tokens":30,"output_tokens":5}}}"#, "\n"
            ),
        )
        .unwrap();

        let msgs = parse_qoder_file_with_migration_ledger(&path, &ledger);
        assert_eq!(
            msgs.len(),
            1,
            "only the native turn may be counted: {msgs:?}"
        );
        assert_eq!(msgs[0].dedup_key.as_deref(), Some("qoder:msg:msg_z_nat"));
        assert_eq!(msgs[0].tokens.input, 30);
        assert_eq!(msgs[0].tokens.output, 5);
    }

    #[test]
    fn test_qoder_imported_prefix_missing_timestamp_fails_closed() {
        // A count-less ledger has only the imported_at boundary. A row without
        // a timestamp proves nothing either way; while the ledger names this
        // file as an import, an unknown row must stay suppressed instead of
        // exiting the prefix and estimating the rest of the imported history.
        let dir = TempDir::new().unwrap();
        let imported_at_ms: i64 = 1_795_564_800_000; // 2026-11-25T00:00:00Z

        let mut ledger = QoderMigrationLedger::default();
        ledger.record_row(
            Some("codex"),
            Some("sess-missing-ts"),
            None,
            imported_at_ms,
            Some("imported"),
            0,
        );

        let path = dir.path().join("sess-missing-ts.jsonl");
        std::fs::write(
            &path,
            concat!(
                r#"{"type":"user","uuid":"mu1","sessionId":"sess-missing-ts","timestamp":"2026-11-20T10:00:00.000Z","message":{"role":"user","content":"imported prompt"}}"#, "\n",
                r#"{"type":"assistant","uuid":"ma1","sessionId":"sess-missing-ts","message":{"id":"msg_m_imp1","role":"assistant","model":"auto","content":[{"type":"text","text":"imported, no timestamp"}]}}"#, "\n",
                r#"{"type":"user","uuid":"mu2","sessionId":"sess-missing-ts","timestamp":"2026-11-21T10:00:00.000Z","message":{"role":"user","content":"more imported history"}}"#, "\n",
                r#"{"type":"assistant","uuid":"ma2","sessionId":"sess-missing-ts","timestamp":"2026-11-22T10:00:00.000Z","message":{"id":"msg_m_imp2","role":"assistant","model":"auto","content":[{"type":"text","text":"imported tail"}]}}"#, "\n",
                r#"{"type":"user","uuid":"mn1","sessionId":"sess-missing-ts","timestamp":"2026-11-26T10:00:00.000Z","message":{"role":"user","content":"native question"}}"#, "\n",
                r#"{"type":"assistant","uuid":"mn2","sessionId":"sess-missing-ts","timestamp":"2026-11-26T10:00:02.000Z","message":{"id":"msg_m_nat","role":"assistant","model":"qwen3.8-max","content":[{"type":"text","text":"native reply"}],"usage":{"input_tokens":70,"output_tokens":9}}}"#, "\n"
            ),
        )
        .unwrap();

        let msgs = parse_qoder_file_with_migration_ledger(&path, &ledger);
        assert_eq!(
            msgs.len(),
            1,
            "only the native turn may be counted: {msgs:?}"
        );
        assert_eq!(msgs[0].dedup_key.as_deref(), Some("qoder:msg:msg_m_nat"));
        assert_eq!(msgs[0].tokens.input, 70);
        assert_eq!(msgs[0].tokens.output, 9);
    }

    #[test]
    fn test_qoder_unsupported_migration_ledger_schema_is_incomplete() {
        // A ledger whose table exists but lacks a required column (a renamed
        // or restructured schema from another Qoder build) cannot be
        // interpreted. Its provenance rows are unknown, so estimates made
        // while it is unreadable must not be cached: fail closed, like an
        // unreadable or partially scanned database.
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("renamed-schema.sqlite");
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute_batch(
            r#"
            CREATE TABLE migration_ledger (
                source_product TEXT NOT NULL,
                target_session TEXT NOT NULL,
                target_jsonl_path TEXT NOT NULL,
                imported_at INTEGER NOT NULL
            );
            "#,
        )
        .unwrap();
        conn.execute(
            "INSERT INTO migration_ledger VALUES ('codex', 'sess-renamed', '/p/sess-renamed.jsonl', 1795564800000)",
            [],
        )
        .unwrap();
        drop(conn);

        let ledger = QoderMigrationLedger::load(&[db_path]);
        assert!(
            !ledger.is_complete(),
            "an unsupported schema must not count as verified provenance"
        );
        assert!(ledger.lookup_by_session_id("sess-renamed").is_none());
    }

    #[test]
    fn test_qoder_imported_history_stays_in_native_estimate_baseline() {
        // The estimator models each usage-less turn's real model input as the
        // transcript so far. An imported conversation is genuinely part of the
        // context a native continuation call carries (it is in the transcript
        // Qoder sends), so the imported characters stay in the baseline.
        // Imported rows themselves emit nothing, so the history is not double
        // counted; excluding it would understate the native turn's input.
        let dir = TempDir::new().unwrap();
        let imported_at_ms: i64 = 1_795_564_800_000; // 2026-11-25T00:00:00Z

        let mut ledger = QoderMigrationLedger::default();
        ledger.record_row(
            Some("codex"),
            Some("sess-baseline"),
            None,
            imported_at_ms,
            Some("imported"),
            2,
        );

        let big_prompt = "x".repeat(4000); // ~1000 estimated input tokens
        let path = dir.path().join("sess-baseline.jsonl");
        std::fs::write(
            &path,
            format!(
                concat!(
                    r#"{{"type":"user","uuid":"bu1","sessionId":"sess-baseline","timestamp":"2026-11-20T10:00:00.000Z","message":{{"role":"user","content":"{big_prompt}"}}}}"#, "\n",
                    r#"{{"type":"assistant","uuid":"ba1","sessionId":"sess-baseline","timestamp":"2026-11-20T10:00:02.000Z","message":{{"id":"msg_b_imp","role":"assistant","model":"auto","content":[{{"type":"text","text":"imported answer"}}]}}}}"#, "\n",
                    r#"{{"type":"user","uuid":"bn1","sessionId":"sess-baseline","businessModelKey":"qwen3.8-max","timestamp":"2026-11-25T10:00:00.000Z","message":{{"role":"user","content":"continue natively"}}}}"#, "\n",
                    r#"{{"type":"assistant","uuid":"bn2","sessionId":"sess-baseline","timestamp":"2026-11-25T10:00:03.000Z","message":{{"id":"msg_b_nat","role":"assistant","model":"auto","content":[{{"type":"text","text":"native reply"}}]}}}}"#, "\n"
                ),
                big_prompt = big_prompt,
            ),
        )
        .unwrap();

        let msgs = parse_qoder_file_with_migration_ledger(&path, &ledger);
        assert_eq!(
            msgs.len(),
            1,
            "only the native turn may be counted: {msgs:?}"
        );
        assert_eq!(msgs[0].dedup_key.as_deref(), Some("qoder:msg:msg_b_nat"));
        // The usage-less native turn is estimated, and its estimate includes
        // the imported context it really carried.
        assert_eq!(msgs[0].cost_source, CostSource::Estimated);
        assert!(
            msgs[0].tokens.input >= 1000,
            "native estimate must include the imported context it carried: {}",
            msgs[0].tokens.input
        );
    }
}

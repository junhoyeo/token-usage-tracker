//! Claude Code session parser
//!
//! Parses JSONL files from `<claude_config_dir>/projects/`, where
//! `claude_config_dir` defaults to `~/.claude` but honors `CLAUDE_CONFIG_DIR`
//! (see `ClientId::Claude` in `clients.rs`).

use super::utils::{
    estimate_tokens, extract_cache_write_1h, extract_i64, extract_string,
    file_modified_timestamp_ms, parse_timestamp_value, read_file_or_none, AnthropicUsage,
    MAX_ARCHIVE_BYTES,
};
use super::{
    normalize_agent_name, normalize_workspace_key, workspace_label_from_key, UnifiedMessage,
};

/// The Anthropic `usage` block, kept reachable under its historical name so
/// `sessions::claudecode::ClaudeUsage` still resolves to the same four fields
/// after the type moved into `sessions::utils`.
pub use super::utils::AnthropicUsage as ClaudeUsage;
use crate::{pricing, provider_identity, TokenBreakdown};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::io::{self, BufRead, BufReader, Read};
use std::path::{Path, PathBuf};

type ParentSubagentTypeCache = HashMap<PathBuf, HashMap<String, String>>;

/// Claude Code entry structure (from JSONL files)
#[derive(Debug, Deserialize)]
pub struct ClaudeEntry {
    #[serde(rename = "type")]
    pub entry_type: String,
    pub timestamp: Option<String>,
    pub message: Option<ClaudeMessage>,
    /// Request ID for deduplication (used with message.id)
    #[serde(rename = "requestId")]
    pub request_id: Option<String>,
    /// True for subagent (sidechain) transcript lines
    #[serde(rename = "isSidechain", default)]
    pub is_sidechain: bool,
    /// Stable subagent identifier within its parent session
    #[serde(rename = "agentId")]
    pub agent_id: Option<String>,
    /// Parent session UUID (present on every sidechain line)
    #[serde(rename = "sessionId")]
    pub session_id: Option<String>,
    /// Optional billing or routing provider emitted by wrappers around Claude Code.
    #[serde(rename = "providerId", alias = "provider_id", alias = "provider")]
    pub provider_id: Option<String>,
    /// The entry's own id. Agent SDK hosts record it as a turn checkpoint.
    #[serde(default)]
    pub uuid: Option<String>,
    /// Which host wrote the line: `cli` for the Claude Code CLI, or the name
    /// an Agent SDK host such as FIDARYN Code passes as its entrypoint.
    #[serde(default)]
    pub entrypoint: Option<String>,
}

/// Client id for lines FIDARYN Code writes through the Claude Agent SDK.
pub const FIDARYN_CODE_CLIENT_ID: &str = "fidaryn-code";

/// FIDARYN Code writes ordinary Claude Code transcripts into the same
/// projects directory, marked only by `"entrypoint":"fidaryn-code"` on each
/// line, so its usage is told apart per entry rather than per scan root.
/// cc-mirror variants keep their own id: they own their config directory.
fn client_for_entrypoint<'a>(client_id: &'a str, entrypoint: Option<&str>) -> &'a str {
    if client_id == "claude" && entrypoint == Some(FIDARYN_CODE_CLIENT_ID) {
        FIDARYN_CODE_CLIENT_ID
    } else {
        client_id
    }
}

/// Preserve explicit Agent SDK host evidence over an ordinary Claude label.
/// Only compare observations of the same request from live transcripts.
pub(crate) fn merge_live_client_attribution(existing: &mut UnifiedMessage, incoming: &str) {
    if existing.client == "claude" && incoming == FIDARYN_CODE_CLIENT_ID {
        existing.client = FIDARYN_CODE_CLIENT_ID.into();
    }
}

/// Meta sidecar written next to nested-layout sidechain transcripts.
/// e.g. `agent-abc123.meta.json` alongside `agent-abc123.jsonl`
#[derive(Debug, Deserialize)]
struct AgentMetaFile {
    #[serde(rename = "agentType")]
    agent_type: Option<String>,
}

#[derive(Debug, Clone)]
struct CcMirrorVariantMetadata {
    name: String,
    provider_id: Option<String>,
}

impl CcMirrorVariantMetadata {
    fn client_id(&self) -> String {
        format!("cc-mirror/{}", sanitize_cc_mirror_segment(&self.name))
    }
}

#[derive(Debug, Deserialize)]
pub struct ClaudeMessage {
    pub model: Option<String>,
    pub usage: Option<AnthropicUsage>,
    /// Message ID for deduplication (used with requestId)
    pub id: Option<String>,
    /// Optional billing or routing provider emitted by wrappers around Claude Code.
    #[serde(rename = "providerId", alias = "provider_id", alias = "provider")]
    pub provider_id: Option<String>,
}

/// Resolve the subagent display name for a sidechain transcript file.
///
/// Tier 1: Read the sibling `.meta.json` sidecar for the `agentType` field.
/// Tier 2: Scan the parent session JSONL for the tool_use that spawned this agent.
/// Tier 3: Fall back to a generic "claude-code-subagent" label.
fn resolve_subagent_name(
    path: &Path,
    parent_session_id: Option<&str>,
    entry_agent_id: Option<&str>,
    parent_cache: &mut ParentSubagentTypeCache,
) -> String {
    let stem = match transcript_stem(path) {
        Some(s) => s,
        None => return normalize_agent_name("claude-code-subagent"),
    };

    // Tier 1: sibling meta.json (e.g. agent-abc123.meta.json next to agent-abc123.jsonl)
    let meta_path = path.with_file_name(format!("{}.meta.json", stem));
    if let Ok(text) = std::fs::read_to_string(&meta_path) {
        if let Ok(meta) = serde_json::from_str::<AgentMetaFile>(&text) {
            if let Some(ref agent_type) = meta.agent_type {
                if !agent_type.trim().is_empty() {
                    return normalize_agent_name(agent_type);
                }
            }
        }
    }

    // Tier 2: parent session tool_use inference
    let lookup_agent_id = entry_agent_id
        .filter(|agent_id| !agent_id.trim().is_empty())
        .map(|agent_id| agent_id.to_string())
        .or_else(|| sidechain_agent_id_from_stem(stem));
    if let (Some(parent_id), Some(agent_id)) = (parent_session_id, lookup_agent_id.as_deref()) {
        if let Some(parent_path) = find_parent_session_path(path, parent_id) {
            if let Some(subagent_type) =
                lookup_subagent_type_in_parent(&parent_path, agent_id, parent_cache)
            {
                return normalize_agent_name(&subagent_type);
            }
        }
    }

    // Tier 3: generic fallback (still visible in the Agents tab)
    normalize_agent_name("claude-code-subagent")
}

/// True for nested-layout workflow orchestration journals
/// (`.../<session>/subagents/**/journal.jsonl`).
///
/// Claude Code writes a `journal.jsonl` alongside `agent-*.jsonl` transcripts to
/// record subagent workflow orchestration (spawn/verdict/result events). It shares
/// the `.jsonl` extension and lives under the recursively-scanned project dir, so
/// the dir-walk discovers it — but it is metadata, NOT a message transcript, and
/// must never be ingested as usage. Its lines carry `type: "started"`/`"result"`
/// (not `user`/`assistant`) so they currently parse to zero usage, but we drop it
/// explicitly so a future journal schema can't silently leak token-like fields.
fn is_workflow_journal(path: &Path) -> bool {
    if !matches!(
        path.file_name().and_then(|n| n.to_str()),
        Some("journal.jsonl" | "journal.jsonl.zst")
    ) {
        return false;
    }
    path.ancestors()
        .any(|ancestor| ancestor.file_name().and_then(|n| n.to_str()) == Some("subagents"))
}

/// Locate the parent main-session JSONL for a sidechain transcript.
///
/// Nested layout: `.../projects/<key>/<session>/subagents/agent-X.jsonl`
///   → parent at `.../projects/<key>/<session>.jsonl`
/// Deep nested layout (workflows): `.../projects/<key>/<session>/subagents/workflows/<wf>/agent-X.jsonl`
///   → parent at `.../projects/<key>/<session>.jsonl`
/// Flat layout: `.../projects/<key>/agent-X.jsonl`
///   → parent at `.../projects/<key>/<session-id>.jsonl`
fn parent_session_paths(sidechain_path: &Path, parent_session_id: &str) -> Vec<PathBuf> {
    let parent_filename = format!("{}.jsonl", parent_session_id);
    let mut candidates = Vec::with_capacity(2);

    // Nested layout: locate the `subagents` directory anywhere in the ancestry.
    // The session dir is its parent and the project dir its grandparent, so the
    // parent session file sits at `<project>/<session>.jsonl`. Anchoring on the
    // `subagents` marker (rather than a fixed depth) handles both the shallow
    // `subagents/agent-X.jsonl` and the deeper `subagents/workflows/<wf>/agent-X.jsonl`.
    for ancestor in sidechain_path.ancestors() {
        if ancestor.file_name().and_then(|n| n.to_str()) == Some("subagents") {
            if let Some(project_dir) = ancestor.parent().and_then(|d| d.parent()) {
                candidates.push(project_dir.join(&parent_filename));
            }
            break;
        }
    }

    // Flat layout, and the existing nested-layout fallback: parent dir is one
    // level up. Preserve this as the lower-priority candidate when nested.
    if let Some(parent_dir) = sidechain_path.parent() {
        let candidate = parent_dir.join(parent_filename);
        if !candidates.contains(&candidate) {
            candidates.push(candidate);
        }
    }
    candidates
}

fn find_parent_session_path(sidechain_path: &Path, parent_session_id: &str) -> Option<PathBuf> {
    parent_session_paths(sidechain_path, parent_session_id)
        .into_iter()
        .flat_map(|plain| {
            let archive = plain.with_extension("jsonl.zst");
            [plain, archive]
        })
        .find(|path| path.exists())
}

/// How far the parent probe reads before giving up. A sidechain transcript's
/// first row is already a sidechain row in practice, so the probe stops almost
/// immediately; this cap only prevents a mislabeled or corrupt file that
/// matches the `agent-*` / `subagents/` layout but carries no sidechain row
/// from triggering a whole-file read on every warm cache validation.
const PARENT_PROBE_MAX_BYTES: u64 = 8 * 1024 * 1024;

/// Resolve the parent transcript that can influence a sidechain's cached agent
/// attribution. The probe follows the parser until its first parseable
/// sidechain row, then returns every candidate in parser precedence order.
/// Missing candidates are retained so their later appearance invalidates the
/// cache.
pub(crate) fn parent_session_paths_for_cache(sidechain_path: &Path) -> Vec<PathBuf> {
    parent_session_paths_for_cache_bounded(sidechain_path, PARENT_PROBE_MAX_BYTES)
}

/// Cap-parameterized core of [`parent_session_paths_for_cache`]. The current
/// line is always read and parsed in full, so a marker on the first row is
/// found regardless of `max_probe_bytes`; the cap only bounds how many *later*
/// rows a marker-less file is scanned for before the probe gives up.
fn parent_session_paths_for_cache_bounded(
    sidechain_path: &Path,
    max_probe_bytes: u64,
) -> Vec<PathBuf> {
    if is_workflow_journal(sidechain_path) {
        return Vec::new();
    }
    let likely_nested = sidechain_path
        .ancestors()
        .any(|ancestor| ancestor.file_name().and_then(|name| name.to_str()) == Some("subagents"));
    let likely_flat =
        transcript_stem(sidechain_path).is_some_and(|stem| stem.starts_with("agent-"));
    if !likely_nested && !likely_flat {
        return Vec::new();
    }

    let Ok(mut reader) = open_transcript(sidechain_path) else {
        return Vec::new();
    };
    let line_limit =
        is_compressed_transcript(sidechain_path).then_some(MAX_CLAUDE_ARCHIVE_LINE_BYTES);
    let mut consumed: u64 = 0;
    let mut line = Vec::new();
    loop {
        line.clear();
        let read = match read_transcript_line(&mut reader, &mut line, line_limit) {
            Ok(0) => break,
            Ok(read) => read,
            Err(_) => break,
        };
        consumed = consumed.saturating_add(read as u64);
        let Ok(line) = std::str::from_utf8(&line) else {
            break;
        };
        if let Ok(entry) = serde_json::from_str::<ClaudeEntry>(line.trim_end()) {
            if entry.is_sidechain {
                if let Some(parent_session_id) = entry
                    .session_id
                    .as_deref()
                    .filter(|session_id| !session_id.trim().is_empty())
                {
                    return parent_session_paths(sidechain_path, parent_session_id);
                }
            }
        }
        if consumed >= max_probe_bytes {
            break;
        }
    }

    Vec::new()
}

/// Scan a parent session JSONL to recover `subagent_type` for a given `agent_id`.
///
/// The parent session contains:
/// - Assistant messages with `tool_use` blocks (`name: "Agent"`, `input.subagent_type`)
/// - User messages with `tool_result` blocks whose text contains `agentId: <hex>`
///
/// We join on `tool_use_id` to map `agentId → subagent_type`.
fn lookup_subagent_type_in_parent(
    parent_path: &Path,
    target_agent_id: &str,
    parent_cache: &mut ParentSubagentTypeCache,
) -> Option<String> {
    if !parent_cache.contains_key(parent_path) {
        parent_cache.insert(
            parent_path.to_path_buf(),
            build_parent_subagent_type_lookup(parent_path)?,
        );
    }

    parent_cache
        .get(parent_path)
        .and_then(|lookup| lookup.get(target_agent_id).cloned())
}

fn build_parent_subagent_type_lookup(parent_path: &Path) -> Option<HashMap<String, String>> {
    let mut reader = open_transcript(parent_path).ok()?;
    let line_limit = is_compressed_transcript(parent_path).then_some(MAX_CLAUDE_ARCHIVE_LINE_BYTES);

    // tool_use.id → subagent_type
    let mut tool_use_types: HashMap<String, String> = HashMap::new();
    // tool_use_id → agentId (from tool_result text)
    let mut agent_id_links: HashMap<String, String> = HashMap::new();

    let mut line = Vec::new();
    loop {
        line.clear();
        match read_transcript_line(&mut reader, &mut line, line_limit) {
            Ok(0) => break,
            Ok(_) => {}
            Err(_) if line_limit.is_some() => return None,
            Err(_) => continue,
        }
        let Ok(line) = std::str::from_utf8(&line) else {
            continue;
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        // Quick pre-filter: skip lines that can't contain what we need
        let has_subagent_type = trimmed.contains("subagent_type");
        let has_agent_id_text = trimmed.contains("agentId:");
        if !has_subagent_type && !has_agent_id_text {
            continue;
        }

        let value: serde_json::Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(_) => continue,
        };

        let content = match value
            .get("message")
            .and_then(|m| m.get("content"))
            .and_then(|c| c.as_array())
        {
            Some(arr) => arr,
            None => continue,
        };

        for block in content {
            let block_type = block.get("type").and_then(|t| t.as_str()).unwrap_or("");

            match block_type {
                "tool_use" if has_subagent_type => {
                    if let (Some(id), Some(subagent_type)) = (
                        block.get("id").and_then(|i| i.as_str()),
                        block
                            .get("input")
                            .and_then(|inp| inp.get("subagent_type"))
                            .and_then(|s| s.as_str()),
                    ) {
                        tool_use_types.insert(id.to_string(), subagent_type.to_string());
                    }
                }
                "tool_result" if has_agent_id_text => {
                    let tool_use_id = match block.get("tool_use_id").and_then(|i| i.as_str()) {
                        Some(id) => id.to_string(),
                        None => continue,
                    };
                    // Walk content blocks looking for "agentId: <hex>" in text
                    let result_content = match block.get("content").and_then(|c| c.as_array()) {
                        Some(arr) => arr,
                        None => continue,
                    };
                    for cb in result_content {
                        if let Some(text) = cb.get("text").and_then(|t| t.as_str()) {
                            if let Some(aid) = extract_agent_id_from_text(text) {
                                agent_id_links.insert(tool_use_id.clone(), aid);
                                break;
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    }

    let mut subagent_types = HashMap::new();
    for (tool_use_id, agent_id) in &agent_id_links {
        if let Some(subagent_type) = tool_use_types.get(tool_use_id) {
            subagent_types.insert(agent_id.clone(), subagent_type.clone());
        }
    }

    Some(subagent_types)
}

fn sidechain_agent_id_from_stem(stem: &str) -> Option<String> {
    let agent_stem = stem.strip_prefix("agent-")?;
    if !agent_stem.contains('-') {
        return Some(agent_stem.to_string());
    }

    let trailing_segment = agent_stem.rsplit('-').next()?;
    if trailing_segment.chars().all(|c| c.is_ascii_hexdigit()) {
        Some(trailing_segment.to_string())
    } else {
        Some(agent_stem.to_string())
    }
}

/// Extract the `agentId` hex string from a tool_result text block.
/// Matches the pattern `agentId: <alphanumeric>` written by Claude Code's Agent tool.
fn extract_agent_id_from_text(text: &str) -> Option<String> {
    let marker = "agentId: ";
    let pos = text.find(marker)?;
    let start = pos + marker.len();
    let rest = &text[start..];
    let end = rest
        .find(|c: char| !c.is_ascii_alphanumeric())
        .unwrap_or(rest.len());
    if end > 0 {
        Some(rest[..end].to_string())
    } else {
        None
    }
}

/// Parse a Claude Code JSONL file
pub fn parse_claude_file(path: &Path) -> Vec<UnifiedMessage> {
    let home_dir = crate::paths::home_dir();
    parse_claude_file_with_home(path, home_dir.as_deref())
}

pub fn parse_claude_file_with_home(path: &Path, home_dir: Option<&Path>) -> Vec<UnifiedMessage> {
    let mut parent_cache = ParentSubagentTypeCache::new();
    parse_claude_file_with_cache_and_home(path, &mut parent_cache, home_dir)
}

pub fn parse_claude_file_with_cache(
    path: &Path,
    parent_cache: &mut ParentSubagentTypeCache,
) -> Vec<UnifiedMessage> {
    let home_dir = crate::paths::home_dir();
    parse_claude_file_with_cache_and_home(path, parent_cache, home_dir.as_deref())
}

pub fn parse_claude_file_with_cache_and_home(
    path: &Path,
    parent_cache: &mut ParentSubagentTypeCache,
    home_dir: Option<&Path>,
) -> Vec<UnifiedMessage> {
    parse_claude_file_internal(path, parent_cache, home_dir, false).messages
}

/// One parse of a transcript, plus the point a later parse can continue from
/// if the file only grows in the meantime.
#[derive(Default)]
pub(crate) struct ClaudeParse {
    pub messages: Vec<UnifiedMessage>,
    pub checkpoint: Option<ClaudeCheckpoint>,
    pub cacheable: bool,
}

/// Where a parse of a transcript stopped, and enough to prove that a later
/// parse may continue from there instead of from byte 0.
///
/// A resume is only sound if the bytes before `consumed_offset` are the bytes
/// this parse read (`prefix_sha256`) and the messages handed back with the
/// checkpoint are the messages it produced (`message_digest`). Everything else
/// the parse loop carries from one line to the next is in `state`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ClaudeCheckpoint {
    client_id: String,
    metadata_provider_hint: Option<String>,
    consumed_offset: u64,
    prefix_sha256: [u8; 32],
    message_count: usize,
    message_digest: [u8; 32],
    /// Digest of every other resume-relevant field in this checkpoint. Cache
    /// shards have no envelope checksum, so a valid-looking mutation of parser
    /// state must make this checkpoint unusable rather than alter appended rows.
    integrity_digest: [u8; 32],
    /// `cache_write_1h` values the end-of-file clamp lowered, by message
    /// index. A streamed duplicate after the checkpoint has to merge against
    /// the unclamped value, exactly as it would in a full parse.
    unclamped_cache_write_1h: Vec<(usize, i64)>,
    state: ClaudeParseState,
}

/// The parse loop's line-to-line state, minus the dedup index, which is
/// rebuilt from the messages themselves (see `claude_dedup_index`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct ClaudeParseState {
    session_id: String,
    /// A genuine record-level billing disagreement must survive an append;
    /// otherwise A + B (Unknown) followed by A becomes incorrectly scoped.
    billing_conflicts: HashSet<usize>,
    provider_confidences: Vec<u8>,
    split_reporting_dedup_keys: HashSet<String>,
    pending_turn_start: bool,
    pending_request_start_timestamp_ms: Option<i64>,
    last_model: Option<String>,
    last_provider_hint: Option<String>,
    suppress_unattributed_tool_results: bool,
    sidechain_agent: Option<String>,
    sidechain_detected: bool,
}

impl ClaudeCheckpoint {
    fn computed_integrity_digest(&self) -> Option<[u8; 32]> {
        // HashSet iteration is randomized, so canonicalize it before hashing.
        let mut split_reporting_dedup_keys = self
            .state
            .split_reporting_dedup_keys
            .iter()
            .collect::<Vec<_>>();
        split_reporting_dedup_keys.sort_unstable();
        let mut billing_conflicts = self
            .state
            .billing_conflicts
            .iter()
            .copied()
            .collect::<Vec<_>>();
        billing_conflicts.sort_unstable();
        let state = (
            &self.state.session_id,
            billing_conflicts,
            &self.state.provider_confidences,
            split_reporting_dedup_keys,
            self.state.pending_turn_start,
            self.state.pending_request_start_timestamp_ms,
            &self.state.last_model,
            &self.state.last_provider_hint,
            self.state.suppress_unattributed_tool_results,
            &self.state.sidechain_agent,
            self.state.sidechain_detected,
        );
        let bytes = bincode::serialize(&(
            &self.client_id,
            &self.metadata_provider_hint,
            self.consumed_offset,
            self.prefix_sha256,
            self.message_count,
            self.message_digest,
            &self.unclamped_cache_write_1h,
            state,
        ))
        .ok()?;
        Some(Sha256::digest(bytes).into())
    }

    pub(crate) fn has_valid_integrity(&self) -> bool {
        self.computed_integrity_digest()
            .is_some_and(|digest| digest == self.integrity_digest)
    }

    #[cfg(test)]
    pub(crate) fn corrupt_state_for_test(&mut self) {
        self.state.pending_turn_start = !self.state.pending_turn_start;
    }
}

/// What a transcript's path and environment decide, independently of its
/// content.
struct ClaudeFileContext {
    workspace_key: Option<String>,
    workspace_label: Option<String>,
    client_id: String,
    metadata_provider_hint: Option<String>,
    file_session_id: String,
    fallback_timestamp: i64,
    /// A `.json` transcript may be a headless document rather than JSONL, and
    /// which one it is depends on the whole file, so it never checkpoints.
    is_json: bool,
}

impl ClaudeFileContext {
    fn new(path: &Path, home_dir: Option<&Path>) -> Self {
        let (workspace_key, workspace_label) = claude_workspace_from_path(path);
        let cc_mirror_metadata = cc_mirror_variant_metadata_from_path(path, home_dir);
        let client_id = cc_mirror_metadata
            .as_ref()
            .map(CcMirrorVariantMetadata::client_id)
            .unwrap_or_else(|| "claude".to_string());
        let metadata_provider_hint = cc_mirror_metadata.and_then(|metadata| metadata.provider_id);
        let file_session_id = transcript_stem(path).unwrap_or("unknown").to_string();
        Self {
            workspace_key,
            workspace_label,
            client_id,
            metadata_provider_hint,
            file_session_id,
            // Never char-estimate tool_result content for Claude Code transcripts.
            //
            // Project transcripts already carry API-reported `usage.input_tokens` on the
            // next assistant turn, and that figure already includes prior tool_result
            // text. Estimating `ceil(chars/4)` on the tool_result row therefore double-
            // counts the same content (tokscale#1011). Bare transcripts under
            // `~/.claude/transcripts/` have the same hazard when a third-party client
            // (e.g. OpenCode) also logs the turn. Explicit tool-result token metadata
            // is still honored — only the char-based fallback is suppressed.
            fallback_timestamp: file_modified_timestamp_ms(path),
            is_json: path.extension().and_then(|s| s.to_str()) == Some("json"),
        }
    }
}

/// Where `parse_claude_lines` starts: byte 0 with nothing parsed, or a
/// verified checkpoint with the messages produced before it.
struct ClaudeParseStart {
    /// `None` keeps the ordinary non-resumable parser off checkpoint work.
    prefix_hasher: Option<Sha256>,
    consumed_offset: u64,
    messages: Vec<UnifiedMessage>,
    state: ClaudeParseState,
    /// The row of the user turn still open at the checkpoint, if any (see
    /// `turn_row` in `parse_claude_lines`).
    turn_row: Option<usize>,
}

const CLAUDE_READ_BUFFER_BYTES: usize = 64 * 1024;
const MAX_CLAUDE_ARCHIVE_LINE_BYTES: usize = 16 * 1024 * 1024;

struct ClaudeArchiveReader<R> {
    decoder: R,
    remaining_bytes: u64,
}

impl<R: Read> Read for ClaudeArchiveReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let limit = buf.len().min((self.remaining_bytes + 1) as usize);
        let count = self.decoder.read(&mut buf[..limit])?;
        self.remaining_bytes = self
            .remaining_bytes
            .checked_sub(count as u64)
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "decoded Claude transcript exceeds archive limit",
                )
            })?;

        Ok(count)
    }
}

// An oversized record is consumed with an empty buffer, leaving the next
// record intact. Decoder errors and the total archive limit still propagate.
fn read_transcript_line(
    reader: &mut impl BufRead,
    line: &mut Vec<u8>,
    limit: Option<usize>,
) -> io::Result<usize> {
    let Some(limit) = limit else {
        return reader.read_until(b'\n', line);
    };
    let read = (&mut *reader).take(limit as u64).read_until(b'\n', line)?;
    if read < limit || line.last() == Some(&b'\n') {
        return Ok(read);
    }
    let skipped = reader.skip_until(b'\n')?;
    if skipped != 0 {
        line.clear();
    }
    Ok(read + skipped)
}

fn is_compressed_transcript(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.ends_with(".jsonl.zst"))
}

pub(crate) fn transcript_stem(path: &Path) -> Option<&str> {
    let stem = path.file_stem()?.to_str()?;
    if is_compressed_transcript(path) {
        stem.strip_suffix(".jsonl")
    } else {
        Some(stem)
    }
}

fn open_transcript(path: &Path) -> io::Result<Box<dyn BufRead>> {
    let file = std::fs::File::open(path)?;
    if is_compressed_transcript(path) {
        let mut decoder = zstd::stream::read::Decoder::new(file)?;
        decoder.window_log_max(26)?;
        return Ok(Box::new(BufReader::with_capacity(
            CLAUDE_READ_BUFFER_BYTES,
            ClaudeArchiveReader {
                decoder,
                remaining_bytes: MAX_ARCHIVE_BYTES,
            },
        )));
    }
    Ok(Box::new(BufReader::with_capacity(
        CLAUDE_READ_BUFFER_BYTES,
        file,
    )))
}

/// Parse a transcript from its first byte, ending in a checkpoint when one is
/// safe to take.
pub(crate) fn parse_claude_file_with_checkpoint(
    path: &Path,
    home_dir: Option<&Path>,
) -> ClaudeParse {
    let mut parent_cache = ParentSubagentTypeCache::new();
    parse_claude_file_internal(path, &mut parent_cache, home_dir, true)
}

/// Continue a transcript's parse from `checkpoint`, given the messages the
/// checkpointed parse produced.
///
/// Returns `None` whenever the result could differ from a full parse: the
/// file did not grow past the checkpoint, its bytes before the checkpoint
/// changed (a rewrite, a truncation followed by new writes), the cached
/// messages are not the ones the checkpoint was taken with, or the path now
/// resolves to a different client. The caller then parses the whole file.
pub(crate) fn resume_claude_file(
    path: &Path,
    home_dir: Option<&Path>,
    checkpoint: &ClaudeCheckpoint,
    cached_messages: &[UnifiedMessage],
) -> Option<ClaudeParse> {
    if is_workflow_journal(path) || is_compressed_transcript(path) {
        return None;
    }
    let context = ClaudeFileContext::new(path, home_dir);
    if context.is_json
        || context.client_id != checkpoint.client_id
        || context.metadata_provider_hint != checkpoint.metadata_provider_hint
        || !checkpoint.has_valid_integrity()
        || checkpoint.state.provider_confidences.len() != checkpoint.message_count
    {
        return None;
    }

    let file = std::fs::File::open(path).ok()?;
    if file.metadata().ok()?.len() <= checkpoint.consumed_offset {
        return None;
    }

    let mut messages = cached_messages.get(..checkpoint.message_count)?.to_vec();
    if claude_message_digest(&messages)? != checkpoint.message_digest {
        return None;
    }
    for &(index, cache_write_1h) in &checkpoint.unclamped_cache_write_1h {
        messages.get_mut(index)?.tokens.cache_write_1h = cache_write_1h;
    }
    let turn_row = open_turn_row(&messages, &checkpoint.state);

    let mut reader = BufReader::with_capacity(CLAUDE_READ_BUFFER_BYTES, file);
    let mut prefix_hasher = Sha256::new();
    let mut remaining = checkpoint.consumed_offset;
    while remaining > 0 {
        let chunk = reader.fill_buf().ok()?;
        if chunk.is_empty() {
            return None;
        }
        let take = chunk
            .len()
            .min(usize::try_from(remaining).unwrap_or(usize::MAX));
        prefix_hasher.update(&chunk[..take]);
        reader.consume(take);
        remaining -= take as u64;
    }
    if prefix_hasher.clone().finalize()[..] != checkpoint.prefix_sha256[..] {
        return None;
    }

    let mut parent_cache = ParentSubagentTypeCache::new();
    Some(parse_claude_lines(
        path,
        &context,
        reader,
        ClaudeParseStart {
            prefix_hasher: Some(prefix_hasher),
            consumed_offset: checkpoint.consumed_offset,
            messages,
            state: checkpoint.state.clone(),
            turn_row,
        },
        &mut parent_cache,
    ))
}

fn parse_claude_file_internal(
    path: &Path,
    parent_cache: &mut ParentSubagentTypeCache,
    home_dir: Option<&Path>,
    capture_checkpoint: bool,
) -> ClaudeParse {
    // Workflow orchestration journals are metadata, not transcripts — never ingest.
    if is_workflow_journal(path) {
        return ClaudeParse {
            messages: Vec::new(),
            checkpoint: None,
            cacheable: true,
        };
    }

    let context = ClaudeFileContext::new(path, home_dir);

    if context.is_json {
        let json_messages = parse_claude_headless_json(
            path,
            &context.file_session_id,
            context.fallback_timestamp,
            context.workspace_key.clone(),
            context.workspace_label.clone(),
            &context.client_id,
            context.metadata_provider_hint.as_deref(),
        );
        if !json_messages.is_empty() {
            let mut json_messages = json_messages;
            for message in &mut json_messages {
                message.claude_entry_uuid = crate::sessions::ClaudeEntryUuid::Absent;
            }
            return ClaudeParse {
                messages: json_messages,
                checkpoint: None,
                cacheable: true,
            };
        }
    }

    let compressed = is_compressed_transcript(path);
    let reader = match open_transcript(path) {
        Ok(reader) => reader,
        Err(_) => {
            return ClaudeParse {
                cacheable: !compressed,
                ..ClaudeParse::default()
            }
        }
    };

    parse_claude_lines(
        path,
        &context,
        reader,
        ClaudeParseStart {
            prefix_hasher: (capture_checkpoint && !compressed).then(Sha256::new),
            consumed_offset: 0,
            messages: Vec::with_capacity(64),
            state: ClaudeParseState {
                session_id: context.file_session_id.clone(),
                provider_confidences: Vec::with_capacity(64),
                ..ClaudeParseState::default()
            },
            turn_row: None,
        },
        parent_cache,
    )
}

/// The row of the user turn a checkpoint leaves open, rebuilt from the
/// checkpointed rows rather than stored, so the checkpoint layout and digest
/// stay as they were.
///
/// A turn is open when no human prompt has followed its first response
/// (`pending_turn_start` is false). Its rows start at the last row marked as
/// a turn start, and the row a later entry-only line (a `<synthetic>` notice)
/// would update is the last one of them that has an entry uuid: the same row
/// a full parse would be holding at that offset.
fn open_turn_row(messages: &[UnifiedMessage], state: &ClaudeParseState) -> Option<usize> {
    if state.pending_turn_start {
        return None;
    }
    let turn_start = messages.iter().rposition(|message| message.is_turn_start)?;
    messages[turn_start..]
        .iter()
        .rposition(|message| {
            matches!(
                message.claude_entry_uuid,
                crate::sessions::ClaudeEntryUuid::Known(_)
            )
        })
        .map(|offset| turn_start + offset)
}

/// Maps each dedup key to the index of its first message, as the parse loop
/// built it: every keyed message the loop pushes registers its key first.
fn claude_dedup_index(messages: &[UnifiedMessage]) -> HashMap<String, usize> {
    let mut index = HashMap::with_capacity(messages.len());
    for (position, message) in messages.iter().enumerate() {
        if let Some(key) = message.dedup_key.as_ref() {
            index.entry(key.clone()).or_insert(position);
        }
    }
    index
}

fn claude_message_digest(messages: &[UnifiedMessage]) -> Option<[u8; 32]> {
    let mut hasher = Sha256::new();
    let mut bytes = Vec::new();
    for message in messages {
        bytes.clear();
        bincode::serialize_into(&mut bytes, message).ok()?;
        hasher.update((bytes.len() as u64).to_le_bytes());
        hasher.update(&bytes);
    }
    Some(hasher.finalize().into())
}

fn parse_claude_lines(
    path: &Path,
    context: &ClaudeFileContext,
    mut reader: impl BufRead,
    start: ClaudeParseStart,
    parent_cache: &mut ParentSubagentTypeCache,
) -> ClaudeParse {
    let client_id = &context.client_id;
    let metadata_provider_hint = context.metadata_provider_hint.as_deref();
    let workspace_key = &context.workspace_key;
    let workspace_label = &context.workspace_label;
    let fallback_timestamp = context.fallback_timestamp;

    let ClaudeParseStart {
        mut prefix_hasher,
        mut consumed_offset,
        mut messages,
        state,
        turn_row: open_turn_row,
    } = start;
    let ClaudeParseState {
        mut session_id,
        mut billing_conflicts,
        mut provider_confidences,
        mut split_reporting_dedup_keys,
        mut pending_turn_start,
        mut pending_request_start_timestamp_ms,
        mut last_model,
        mut last_provider_hint,
        mut suppress_unattributed_tool_results,
        mut sidechain_agent,
        mut sidechain_detected,
    } = state;
    // `session_id` and the fields below are the state a checkpoint carries.
    //
    // `processed_hashes` maps dedup_key to the index in `messages` of the first occurrence.
    // CC's streaming API writes the same messageId:requestId multiple times as the
    // response streams in; later entries often carry more complete token counts.
    // We merge duplicates using per-field max to always keep the highest value seen
    // for each token type, ensuring we capture the most complete record.
    //
    // `split_reporting_dedup_keys` holds the dedup keys whose stored `input` came
    // from a usage object that reports the prompt/caching split, and is therefore
    // safe to max against. See `merge_claude_duplicate`.
    //
    // `pending_turn_start` tracks whether the previous entry was a user message,
    // so the next assistant message can be marked as a turn start.
    //
    // Claude Code writes local API-error and auth notices as assistant messages
    // with `<synthetic>` rather than an API model. A following tool result has
    // no model of its own, so it must not inherit that placeholder and turn a
    // char estimate into unpriceable usage: `suppress_unattributed_tool_results`.
    //
    // Sidechain detection state is resolved lazily on the first parseable entry.
    let mut processed_hashes = claude_dedup_index(&messages);
    // Rows this pass creates get an explicit entry-uuid state below; rows a
    // resume brought from the cache keep theirs.
    let fresh_from = messages.len();
    // The row of the current user turn's latest response. A later assistant
    // entry that adds no row of its own (a `<synthetic>` notice, a fallback
    // note) still ends the turn, so it moves that row's entry uuid. A resume
    // rebuilds it from the checkpointed rows (`open_turn_row`).
    let mut turn_row: Option<usize> = open_turn_row;
    let mut headless_state = ClaudeHeadlessState::default();
    let mut buffer = Vec::with_capacity(4096);
    let mut raw_line = Vec::with_capacity(4096);
    // The file's last byte, once read, decides whether the final line was
    // complete. A resume starts right after a newline.
    let mut ends_with_newline = consumed_offset > 0;
    // Set once anything read so far depends on more than the bytes before the
    // current offset: a message stamped with the file's mtime (which moves as
    // the file grows), a headless message, or a read error.
    let mut checkpoint_blocked = context.is_json;
    let compressed = is_compressed_transcript(path);
    let line_limit = compressed.then_some(MAX_CLAUDE_ARCHIVE_LINE_BYTES);

    loop {
        raw_line.clear();
        match read_transcript_line(&mut reader, &mut raw_line, line_limit) {
            Ok(0) => break,
            Ok(read) => {
                if let Some(prefix_hasher) = prefix_hasher.as_mut() {
                    prefix_hasher.update(&raw_line);
                }
                consumed_offset += read as u64;
                ends_with_newline = raw_line.last() == Some(&b'\n');
            }
            Err(_) if compressed => return ClaudeParse::default(),
            Err(_) => {
                checkpoint_blocked = true;
                continue;
            }
        }
        // A line that is not UTF-8 is skipped, as `BufRead::lines` would.
        let Ok(line) = std::str::from_utf8(&raw_line) else {
            continue;
        };

        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        let mut handled = false;
        buffer.clear();
        buffer.extend_from_slice(trimmed.as_bytes());
        if let Ok(entry) = simd_json::from_slice::<ClaudeEntry>(&mut buffer) {
            // Detect sidechain on the first parseable entry (any type).
            // All lines in a subagent file carry isSidechain: true.
            if !sidechain_detected {
                sidechain_detected = true;
                if entry.is_sidechain {
                    // Use parent session ID to fix inflated session counts
                    if let Some(ref parent_id) = entry.session_id {
                        session_id = parent_id.clone();
                    }
                    sidechain_agent = Some(resolve_subagent_name(
                        path,
                        entry.session_id.as_deref(),
                        entry.agent_id.as_deref(),
                        parent_cache,
                    ));
                }
            }

            let client_id = client_for_entrypoint(client_id, entry.entrypoint.as_deref());
            if entry.entry_type == "user" || entry.entry_type == "tool_result" {
                let tool_result_message = extract_claude_tool_result_message(
                    trimmed,
                    ClaudeToolResultContext {
                        entry: &entry,
                        last_model: last_model.as_deref(),
                        last_provider_hint: last_provider_hint.as_deref(),
                        client_id,
                        default_provider_hint: metadata_provider_hint,
                        session_id: &session_id,
                        fallback_timestamp,
                        workspace_key: workspace_key.clone(),
                        workspace_label: workspace_label.clone(),
                        sidechain_agent: sidechain_agent.clone(),
                        suppress_unattributed: suppress_unattributed_tool_results,
                        allow_char_estimate: false,
                    },
                );

                let entry_timestamp_ms = parse_claude_entry_timestamp(entry.timestamp.as_deref());
                // Without the entry's own timestamp the result may be stamped
                // with the file's mtime.
                if tool_result_message.is_some() && entry_timestamp_ms.is_none() {
                    checkpoint_blocked = true;
                }

                if let Some(timestamp_ms) = entry_timestamp_ms {
                    pending_request_start_timestamp_ms = Some(timestamp_ms);
                }

                if entry.entry_type == "user" && is_human_turn(trimmed) {
                    pending_turn_start = true;
                    turn_row = None;
                }

                if let Some(tool_message) = tool_result_message {
                    if let Some(ref dedup_key) = tool_message.dedup_key {
                        if let Some(&existing_idx) = processed_hashes.get(dedup_key) {
                            let mut billing_conflicted = billing_conflicts.contains(&existing_idx);
                            merge_claude_tool_result_duplicate(
                                &mut messages[existing_idx],
                                &tool_message,
                                &mut billing_conflicted,
                            );
                            if billing_conflicted {
                                billing_conflicts.insert(existing_idx);
                            }
                            continue;
                        }
                        processed_hashes.insert(dedup_key.clone(), messages.len());
                    }
                    let provider_confidence =
                        stored_claude_provider_confidence(&tool_message.provider_id);
                    messages.push(tool_message);
                    provider_confidences.push(provider_confidence);
                }
                continue;
            }

            // Only process assistant messages with usage data
            if entry.entry_type == "assistant" {
                let line_uuid = entry
                    .uuid
                    .as_deref()
                    .map(crate::sessions::ClaudeEntryUuid::from_entry_uuid);
                // Inline sidechain entries in a main transcript belong to a
                // subagent, not to the user turn.
                let tracks_turn = !entry.is_sidechain || sidechain_agent.is_some();
                let ends_turn_row = |messages: &mut Vec<UnifiedMessage>| {
                    if let (true, Some(index), Some(uuid)) = (tracks_turn, turn_row, line_uuid) {
                        messages[index].claude_entry_uuid = uuid;
                    }
                };
                let message = match entry.message {
                    Some(m) => m,
                    None => {
                        ends_turn_row(&mut messages);
                        continue;
                    }
                };

                if let Some(model) = message.model.as_deref() {
                    if is_claude_synthetic_placeholder_model(model) {
                        last_model = None;
                        last_provider_hint = None;
                        pending_request_start_timestamp_ms = None;
                        suppress_unattributed_tool_results = true;
                        ends_turn_row(&mut messages);
                        continue;
                    }
                    suppress_unattributed_tool_results = false;
                    last_model = Some(model.to_string());
                    last_provider_hint = message
                        .provider_id
                        .as_deref()
                        .or(entry.provider_id.as_deref())
                        .map(str::to_string);
                }

                let usage = match message.usage {
                    Some(u) => u,
                    None => {
                        ends_turn_row(&mut messages);
                        continue;
                    }
                };

                let billing_identity = super::BillingIdentity::from_explicit(
                    message
                        .provider_id
                        .as_deref()
                        .or(entry.provider_id.as_deref())
                        .or(metadata_provider_hint),
                    if message.provider_id.is_some() || entry.provider_id.is_some() {
                        super::BillingIdentityOrigin::ExplicitRecord
                    } else {
                        super::BillingIdentityOrigin::ExplicitSession
                    },
                );
                let duplicate_provider_choice = claude_provider_choice_from_parts(
                    message.model.as_deref(),
                    message
                        .provider_id
                        .as_deref()
                        .or(entry.provider_id.as_deref())
                        .or(metadata_provider_hint),
                );

                // Advisor usage may arrive on a later streaming duplicate. Process it
                // after assembling the parent, rather than skipping that entire row.
                let pending_hash = match (&message.id, &entry.request_id) {
                    (Some(msg_id), Some(req_id)) => Some(format!("{msg_id}:{req_id}")),
                    (Some(msg_id), None) => Some(format!("message:{msg_id}")),
                    _ => None,
                };
                let existing_idx = pending_hash
                    .as_ref()
                    .and_then(|hash| processed_hashes.get(hash).copied());
                let parent_idx = if let Some(existing_idx) = existing_idx {
                    let hash = pending_hash.as_ref().unwrap();
                    merge_claude_duplicate(
                        &mut messages[existing_idx],
                        &usage,
                        parse_claude_entry_timestamp(entry.timestamp.as_deref()),
                        split_reporting_dedup_keys.contains(hash),
                    );
                    if usage.reports_cache_split() {
                        split_reporting_dedup_keys.insert(hash.clone());
                    }
                    let existing = &mut messages[existing_idx];
                    merge_live_client_attribution(existing, client_id);
                    let same_model = message.model.as_deref().is_none_or(|raw| {
                        raw == existing
                            .pricing_model_id
                            .as_deref()
                            .unwrap_or(&existing.model_id)
                    });
                    let weaker_identity = matches!(
                        (&existing.billing_identity, &billing_identity),
                        (
                            super::BillingIdentity::Known {
                                origin: super::BillingIdentityOrigin::ExplicitRecord,
                                ..
                            },
                            super::BillingIdentity::Known {
                                origin: super::BillingIdentityOrigin::ExplicitSession,
                                ..
                            }
                        )
                    );
                    let conflicting_records = matches!((&existing.billing_identity, &billing_identity),
                        (super::BillingIdentity::Known { id: first, origin: super::BillingIdentityOrigin::ExplicitRecord },
                         super::BillingIdentity::Known { id: second, origin: super::BillingIdentityOrigin::ExplicitRecord }) if first != second);
                    if same_model && conflicting_records {
                        existing.billing_identity = super::BillingIdentity::Unknown;
                        billing_conflicts.insert(existing_idx);
                    } else if same_model
                        && !weaker_identity
                        && billing_identity.id().is_some()
                        && !billing_conflicts.contains(&existing_idx)
                    {
                        existing.billing_identity = billing_identity.clone();
                    }
                    if let Some(choice) = duplicate_provider_choice {
                        update_claude_provider_id(
                            &mut messages[existing_idx].provider_id,
                            &mut provider_confidences[existing_idx],
                            choice,
                        );
                    }
                    existing_idx
                } else {
                    let raw_model = match message.model {
                        Some(m) => m,
                        None => {
                            ends_turn_row(&mut messages);
                            continue;
                        }
                    };
                    let provider_choice = claude_provider_choice(
                        &raw_model,
                        message
                            .provider_id
                            .as_deref()
                            .or(entry.provider_id.as_deref())
                            .or(metadata_provider_hint),
                    );
                    let provider_confidence = provider_choice.confidence;
                    let model = canonicalize_claude_model(&raw_model);

                    let parsed_timestamp = parse_claude_entry_timestamp(entry.timestamp.as_deref());
                    if pending_request_start_timestamp_ms.is_none() && parsed_timestamp.is_none() {
                        checkpoint_blocked = true;
                    }
                    let timestamp = pending_request_start_timestamp_ms
                        .unwrap_or_else(|| parsed_timestamp.unwrap_or(fallback_timestamp));
                    let duration_ms =
                        duration_between_ms(pending_request_start_timestamp_ms, parsed_timestamp);

                    // Insert dedup index only after all checks pass, right before push
                    let dedup_key = pending_hash.inspect(|hash| {
                        processed_hashes.insert(hash.clone(), messages.len());
                        if usage.reports_cache_split() {
                            split_reporting_dedup_keys.insert(hash.clone());
                        }
                    });

                    let mut unified = UnifiedMessage::new_with_dedup(
                        client_id,
                        model,
                        provider_choice.id,
                        session_id.clone(),
                        timestamp,
                        {
                            let cache_write = usage.cache_creation_input_tokens.unwrap_or(0).max(0);
                            TokenBreakdown {
                                input: usage.input_tokens.unwrap_or(0).max(0),
                                output: usage.output_tokens.unwrap_or(0).max(0),
                                cache_read: usage.cache_read_input_tokens.unwrap_or(0).max(0),
                                cache_write,
                                // Unclamped here on purpose: a snapshot whose
                                // summed total is missing while the 1-hour split
                                // is present would otherwise lose the split before
                                // a later duplicate supplies the total. The
                                // invariant is restored once per file below.
                                cache_write_1h: usage.cache_write_1h_raw(),
                                reasoning: 0,
                            }
                        },
                        0.0,
                        dedup_key,
                    );
                    unified.billing_identity = billing_identity;
                    unified.preserve_pricing_model(&raw_model);
                    unified.duration_ms = duration_ms;
                    unified.agent = sidechain_agent
                        .clone()
                        .map(crate::sessions::SharedStr::from);
                    unified.set_workspace(workspace_key.clone(), workspace_label.clone());
                    // Mark the first assistant response after a user message as a turn start
                    if pending_turn_start {
                        unified.is_turn_start = true;
                        pending_turn_start = false;
                    }
                    messages.push(unified);
                    provider_confidences.push(provider_confidence);
                    // Consume the pending request-start timestamp so a back-to-back
                    // assistant message with no intervening user entry doesn't reuse
                    // it and report an inflated duration. Streaming duplicates of
                    // this same message have already been captured in the dedup map
                    // above, so they merge via merge_claude_duplicate without needing
                    // the global pending value again.
                    pending_request_start_timestamp_ms = None;
                    messages.len() - 1
                };

                if let Some(uuid) = line_uuid {
                    messages[parent_idx].claude_entry_uuid = uuid;
                }
                if tracks_turn {
                    turn_row = Some(parent_idx);
                }

                let parent = &messages[parent_idx];
                let advisors = claude_advisor_messages(&usage, parent);
                for (mut advisor, advisor_usage) in advisors {
                    let choice = claude_provider_choice(
                        &advisor.model_id,
                        message
                            .provider_id
                            .as_deref()
                            .or(entry.provider_id.as_deref())
                            .or(metadata_provider_hint),
                    );
                    if let Some(ref key) = advisor.dedup_key {
                        if let Some(&index) = processed_hashes.get(key) {
                            // An advisor is supplementary usage, not another timed turn.
                            merge_claude_duplicate(
                                &mut messages[index],
                                &advisor_usage,
                                None,
                                split_reporting_dedup_keys.contains(key),
                            );
                            if advisor_usage.reports_cache_split() {
                                split_reporting_dedup_keys.insert(key.clone());
                            }
                            update_claude_provider_id(
                                &mut messages[index].provider_id,
                                &mut provider_confidences[index],
                                choice,
                            );
                            continue;
                        }
                        processed_hashes.insert(key.clone(), messages.len());
                        if advisor_usage.reports_cache_split() {
                            split_reporting_dedup_keys.insert(key.clone());
                        }
                    }
                    advisor.provider_id = choice.id.into();
                    messages.push(advisor);
                    provider_confidences.push(choice.confidence);
                }
                handled = true;
            }
        }

        if handled {
            continue;
        }

        if let Some(message) = process_claude_headless_line(
            trimmed,
            &session_id,
            &mut headless_state,
            fallback_timestamp,
            client_id,
            metadata_provider_hint,
        ) {
            // A headless message may carry the file's mtime as its timestamp.
            checkpoint_blocked = true;
            let mut message = message;
            message.set_workspace(workspace_key.clone(), workspace_label.clone());
            let provider_confidence = stored_claude_provider_confidence(&message.provider_id);
            messages.push(message);
            provider_confidences.push(provider_confidence);
        }
    }

    // A headless stream still open at the end of the file is completed below
    // from whatever it accumulated; the lines after it would change that.
    if headless_state != ClaudeHeadlessState::default() {
        checkpoint_blocked = true;
    }
    if let Some(message) = finalize_headless_state(
        &mut headless_state,
        &session_id,
        fallback_timestamp,
        client_id,
        metadata_provider_hint,
    ) {
        let mut message = message;
        message.set_workspace(workspace_key.clone(), workspace_label.clone());
        let provider_confidence = stored_claude_provider_confidence(&message.provider_id);
        messages.push(message);
        provider_confidences.push(provider_confidence);
    }

    reconcile_advisor_metadata(&mut messages, true);
    for message in messages.iter_mut().skip(fresh_from) {
        if message.claude_entry_uuid == crate::sessions::ClaudeEntryUuid::Unknown {
            message.claude_entry_uuid = crate::sessions::ClaudeEntryUuid::Absent;
        }
    }

    // Duplicate assembly is done, so the documented invariant
    // (`cache_write_1h` never exceeds `cache_write`) is restored here. An
    // initially inconsistent partial record — a 1-hour split arriving before
    // the summed total — keeps its split through the per-field maxima above
    // and is only now clamped against the assembled total.
    let mut unclamped_cache_write_1h = Vec::new();
    for (index, message) in messages.iter_mut().enumerate() {
        if message.tokens.cache_write_1h > message.tokens.cache_write {
            unclamped_cache_write_1h.push((index, message.tokens.cache_write_1h));
        }
        message.tokens.cache_write_1h = message
            .tokens
            .cache_write_1h
            .min(message.tokens.cache_write);
    }

    // A last line without its newline may still be being written, so only a
    // parse that ended on a complete line can be continued.
    let checkpoint = if checkpoint_blocked || !ends_with_newline {
        None
    } else {
        prefix_hasher.and_then(|prefix_hasher| {
            let message_digest = claude_message_digest(&messages)?;
            let mut checkpoint = ClaudeCheckpoint {
                client_id: client_id.clone(),
                metadata_provider_hint: context.metadata_provider_hint.clone(),
                consumed_offset,
                prefix_sha256: prefix_hasher.finalize().into(),
                message_count: messages.len(),
                message_digest,
                integrity_digest: [0; 32],
                unclamped_cache_write_1h,
                state: ClaudeParseState {
                    session_id,
                    billing_conflicts,
                    provider_confidences,
                    split_reporting_dedup_keys,
                    pending_turn_start,
                    pending_request_start_timestamp_ms,
                    last_model,
                    last_provider_hint,
                    suppress_unattributed_tool_results,
                    sidechain_agent,
                    sidechain_detected,
                },
            };
            checkpoint.integrity_digest = checkpoint.computed_integrity_digest()?;
            Some(checkpoint)
        })
    };

    ClaudeParse {
        messages,
        checkpoint,
        cacheable: true,
    }
}

/// Reconcile supplementary advisor rows after parents have finished merging.
/// Stable keys preserve this relationship across streaming, retained history,
/// checkpoint resumes, and cross-file deduplication. Return changed rows so a
/// caller holding estimated costs can reprice them against the final channel.
pub(crate) fn reconcile_advisor_billing(messages: &mut [UnifiedMessage]) -> Vec<usize> {
    reconcile_advisor_metadata(messages, false)
}

fn reconcile_advisor_metadata(
    messages: &mut [UnifiedMessage],
    live_transcript: bool,
) -> Vec<usize> {
    let parents = claude_dedup_index(messages);
    let mut changed = Vec::new();
    for index in 0..messages.len() {
        if messages[index].message_count != 0 || messages[index].has_authoritative_cost() {
            continue;
        }
        let parent_index = messages[index].dedup_key.as_deref().and_then(|key| {
            let (parent_key, position) = key.rsplit_once(":advisor:")?;
            position.parse::<usize>().ok()?;
            parents.get(parent_key).copied()
        });
        if let Some(parent_index) =
            parent_index.filter(|&parent_index| messages[parent_index].message_count > 0)
        {
            if live_transcript && messages[parent_index].client == FIDARYN_CODE_CLIENT_ID {
                // A later duplicate can reveal the host without repeating its advisor usage.
                merge_live_client_attribution(&mut messages[index], FIDARYN_CODE_CLIENT_ID);
            }
            if messages[index].billing_identity != messages[parent_index].billing_identity {
                messages[index].billing_identity = messages[parent_index].billing_identity.clone();
                changed.push(index);
            }
        }
    }
    changed
}

// Top-level usage already sums the main-model iterations, excluding advisors.
// Keep each advisor's position in the original array so repeated snapshots and
// forked transcripts identify the same call, including same-model advisors.
pub(crate) fn claude_advisor_messages(
    usage: &AnthropicUsage,
    parent: &UnifiedMessage,
) -> Vec<(UnifiedMessage, AnthropicUsage)> {
    let Some(iterations) = usage.iterations.as_ref().and_then(Value::as_array) else {
        return Vec::new();
    };
    iterations
        .iter()
        .enumerate()
        .filter_map(|(index, iteration)| {
            if iteration.get("type").and_then(Value::as_str) != Some("advisor_message") {
                return None;
            }
            let model = iteration.get("model").and_then(Value::as_str)?;
            if model.trim().is_empty() || is_claude_synthetic_placeholder_model(model) {
                return None;
            }
            // A malformed optional iteration must not discard the parent's usage.
            let usage: AnthropicUsage = serde_json::from_value(iteration.clone()).ok()?;
            let mut advisor = UnifiedMessage::new_with_dedup(
                parent.client.clone(),
                canonicalize_claude_model(model),
                parent.provider_id.clone(),
                parent.session_id.clone(),
                parent.timestamp,
                TokenBreakdown {
                    cache_write_1h: usage.cache_write_1h_raw(),
                    ..usage.to_breakdown()
                },
                0.0,
                parent
                    .dedup_key
                    .as_ref()
                    .map(|key| format!("{key}:advisor:{index}")),
            );
            advisor.billing_identity = parent.billing_identity.clone();
            advisor.preserve_pricing_model(model);
            advisor.message_count = 0;
            advisor.agent.clone_from(&parent.agent);
            advisor.set_workspace(parent.workspace_key.clone(), parent.workspace_label.clone());
            Some((advisor, usage))
        })
        .collect()
}

fn claude_workspace_from_path(path: &Path) -> (Option<String>, Option<String>) {
    let components: Vec<String> = path
        .components()
        .map(|component| component.as_os_str().to_string_lossy().to_string())
        .collect();

    for window in components.windows(3) {
        if window[0] == ".claude" && window[1] == "projects" {
            let key = normalize_workspace_key(&window[2]);
            let label = key.as_deref().and_then(workspace_label_from_key);
            return (key, label);
        }
    }

    for window in components.windows(5) {
        if window[0] == ".cc-mirror" && window[2] == "config" && window[3] == "projects" {
            let key = normalize_workspace_key(&window[4]);
            let label = key.as_deref().and_then(workspace_label_from_key);
            return (key, label);
        }
    }

    for window in components.windows(2).rev() {
        if window[0] == "projects" {
            let key = normalize_workspace_key(&window[1]);
            let label = key.as_deref().and_then(workspace_label_from_key);
            return (key, label);
        }
    }

    (None, None)
}

fn sanitize_cc_mirror_segment(raw: &str) -> String {
    let mut segment: String = raw
        .trim()
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.') {
                ch.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();

    while segment.contains("--") {
        segment = segment.replace("--", "-");
    }
    let mut segment = segment
        .trim_matches(|ch| matches!(ch, '-' | '_' | '.'))
        .to_string();
    if segment.len() > 96 {
        segment.truncate(96);
        segment = segment
            .trim_matches(|ch| matches!(ch, '-' | '_' | '.'))
            .to_string();
    }
    if segment.is_empty() {
        "variant".to_string()
    } else {
        segment
    }
}

fn cc_mirror_provider_id(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.eq_ignore_ascii_case("mirror") {
        return Some("anthropic".to_string());
    }
    provider_identity::canonical_provider(trimmed)
}

fn cc_mirror_variant_metadata_from_path(
    path: &Path,
    home_dir: Option<&Path>,
) -> Option<CcMirrorVariantMetadata> {
    let variant_dir = crate::cc_mirror::variant_dir_from_session_path(path, home_dir)?;
    let variant_name = variant_dir.file_name()?.to_string_lossy().to_string();
    let variant_path = crate::cc_mirror::variant_file_path(&variant_dir);
    let metadata = crate::cc_mirror::read_variant_file(&variant_path);

    let name = metadata
        .as_ref()
        .and_then(|metadata| metadata.name.as_deref())
        .filter(|name| !name.trim().is_empty())
        .unwrap_or(&variant_name)
        .to_string();
    let provider_id = metadata
        .as_ref()
        .and_then(|metadata| {
            metadata
                .provider_id
                .as_deref()
                .or(metadata.provider.as_deref())
        })
        .map(str::to_string);

    Some(CcMirrorVariantMetadata { name, provider_id })
}

fn parse_claude_entry_timestamp(timestamp: Option<&str>) -> Option<i64> {
    timestamp
        .and_then(|ts| chrono::DateTime::parse_from_rfc3339(ts).ok())
        .map(|dt| dt.timestamp_millis())
}

fn duration_between_ms(start_ms: Option<i64>, end_ms: Option<i64>) -> Option<i64> {
    let duration = end_ms?.saturating_sub(start_ms?);
    (duration > 0).then_some(duration)
}

fn merge_claude_duplicate(
    existing: &mut UnifiedMessage,
    usage: &AnthropicUsage,
    parsed_timestamp: Option<i64>,
    existing_input_is_split: bool,
) {
    // Per-field max merge: each token field is updated independently.
    let t = &mut existing.tokens;
    // `input` is the exception. `input_tokens` is only comparable across entries
    // when each one reports the prompt/caching split: Anthropic counts the
    // uncached remainder there, so the max of two genuine entries is the larger
    // remainder. An entry that omits the cache keys is a bare prompt snapshot,
    // and max-ing its whole-prompt figure against a sibling's remainder leaves
    // `input` describing one prompt while `cache_read` describes another.
    //
    // So when only one side describes the split, that side wins outright instead
    // of being compared. When both or neither do, the units agree and the max
    // stands.
    match (usage.reports_cache_split(), existing_input_is_split) {
        // The entry describes the split, so its remainder supersedes a snapshot.
        // A cache-key-bearing entry can still be silent about input_tokens
        // though, and silence is not a claim of zero, so leave the stored value
        // alone unless the entry actually states one.
        (true, false) => {
            if let Some(input) = usage.input_tokens {
                t.input = input.max(0);
            }
        }
        (false, true) => {}
        (true, true) | (false, false) => {
            t.input = t.input.max(usage.input_tokens.unwrap_or(0).max(0));
        }
    }
    t.output = t.output.max(usage.output_tokens.unwrap_or(0).max(0));
    t.cache_read = t
        .cache_read
        .max(usage.cache_read_input_tokens.unwrap_or(0).max(0));
    t.cache_write = t
        .cache_write
        .max(usage.cache_creation_input_tokens.unwrap_or(0).max(0));
    // No clamp against the running total here: an intermediate partial total
    // would discard a larger split before a later duplicate supplies the full
    // total. The invariant is restored once per file after duplicate assembly.
    t.cache_write_1h = t.cache_write_1h.max(usage.cache_write_1h_raw());

    if let Some(timestamp_ms) = parsed_timestamp {
        if timestamp_ms >= existing.timestamp {
            let new_duration = timestamp_ms.saturating_sub(existing.timestamp);
            if new_duration > 0 {
                // Duplicates can arrive out of order (e.g. late-processed
                // streaming chunks), so never let a later-processed duplicate
                // with an earlier completion timestamp shrink a duration
                // already established by another duplicate.
                existing.duration_ms = Some(existing.duration_ms.unwrap_or(0).max(new_duration));
            }
        }
    }
}

/// Merge two cached/live copies of the same globally-stable Claude response.
///
/// A scan can observe one transcript mid-stream and later find the completed
/// replay in a fork. The parser already applies per-field maxima to streaming
/// duplicates inside one file; cross-file/cache dedup must preserve the same
/// monotonic completeness contract instead of keeping whichever path sorted
/// first.
pub(crate) fn merge_message_completeness(
    existing: &mut UnifiedMessage,
    candidate: &UnifiedMessage,
) {
    // `input` follows the same rule as `merge_claude_duplicate` (#1392): a copy
    // whose cache buckets are populated reports Anthropic's uncached
    // remainder, while a copy with empty cache buckets may be a bare prompt
    // snapshot counting the whole prompt. Max-ing the two would describe one
    // prompt in `input` and another in `cache_read`, so the cache-bearing copy
    // wins outright. The per-message flag the in-file merge uses does not
    // survive the cache, so presence of cached tokens stands in for it; when
    // both or neither copy has cached tokens the units agree and max stands
    // (with no cached tokens the remainder IS the whole prompt).
    let existing_has_cache = existing.tokens.cache_read > 0 || existing.tokens.cache_write > 0;
    let candidate_has_cache = candidate.tokens.cache_read > 0 || candidate.tokens.cache_write > 0;
    // A cache-bearing copy can still be silent about `input_tokens` (parsed as
    // 0, see `merge_claude_duplicate`); silence is not a claim of zero, so it
    // only wins when it actually states a positive remainder.
    existing.tokens.input = match (existing_has_cache, candidate_has_cache) {
        (true, false) if existing.tokens.input > 0 => existing.tokens.input,
        (false, true) if candidate.tokens.input > 0 => candidate.tokens.input,
        _ => existing.tokens.input.max(candidate.tokens.input),
    };
    existing.tokens.output = existing.tokens.output.max(candidate.tokens.output);
    existing.tokens.cache_read = existing.tokens.cache_read.max(candidate.tokens.cache_read);
    existing.tokens.cache_write = existing
        .tokens
        .cache_write
        .max(candidate.tokens.cache_write);
    existing.tokens.cache_write_1h = existing
        .tokens
        .cache_write_1h
        .max(candidate.tokens.cache_write_1h)
        .min(existing.tokens.cache_write);
    existing.tokens.reasoning = existing.tokens.reasoning.max(candidate.tokens.reasoning);
    existing.duration_ms = match (existing.duration_ms, candidate.duration_ms) {
        (Some(left), Some(right)) => Some(left.max(right)),
        (None, right) => right,
        (left, None) => left,
    };
    existing.message_count = existing.message_count.max(candidate.message_count);
    existing.is_turn_start |= candidate.is_turn_start;
    existing.model_attribution_conflicted |= candidate.model_attribution_conflicted;

    if existing.workspace_key.is_none() {
        existing.workspace_key.clone_from(&candidate.workspace_key);
    }
    if existing.workspace_label.is_none() {
        existing
            .workspace_label
            .clone_from(&candidate.workspace_label);
    }
    if existing.session_title.is_none() {
        existing.session_title.clone_from(&candidate.session_title);
    }
    if existing.agent.is_none() {
        existing.agent.clone_from(&candidate.agent);
    }
    if candidate.has_authoritative_cost() && !existing.has_authoritative_cost() {
        existing.cost = candidate.cost;
        // Authoritative amount and its model/channel evidence are one record.
        existing.model_id.clone_from(&candidate.model_id);
        existing.provider_id.clone_from(&candidate.provider_id);
        existing
            .pricing_model_id
            .clone_from(&candidate.pricing_model_id);
        existing
            .billing_identity
            .clone_from(&candidate.billing_identity);
        existing.service_tier.clone_from(&candidate.service_tier);
        existing.mark_provider_reported_cost();
    }
}

fn merge_claude_tool_result_duplicate(
    existing: &mut UnifiedMessage,
    incoming: &UnifiedMessage,
    billing_conflicted: &mut bool,
) {
    merge_live_client_attribution(existing, &incoming.client);
    existing.tokens.input = existing.tokens.input.max(incoming.tokens.input.max(0));
    if incoming.timestamp >= existing.timestamp {
        existing.set_timestamp(incoming.timestamp);
    }

    let weaker_identity = matches!(
        (&existing.billing_identity, &incoming.billing_identity),
        (
            super::BillingIdentity::Known {
                origin: super::BillingIdentityOrigin::ExplicitRecord,
                ..
            },
            super::BillingIdentity::Known {
                origin: super::BillingIdentityOrigin::ExplicitSession,
                ..
            }
        )
    );
    let conflicting_records = matches!(
        (&existing.billing_identity, &incoming.billing_identity),
        (
            super::BillingIdentity::Known {
                id: first,
                origin: super::BillingIdentityOrigin::ExplicitRecord,
            },
            super::BillingIdentity::Known {
                id: second,
                origin: super::BillingIdentityOrigin::ExplicitRecord,
            }
        ) if first != second
    );
    if conflicting_records {
        existing.billing_identity = super::BillingIdentity::Unknown;
        *billing_conflicted = true;
    } else if !weaker_identity && incoming.billing_identity.id().is_some() && !*billing_conflicted {
        existing.billing_identity = incoming.billing_identity.clone();
    }
}

struct ClaudeToolResultUsage {
    input_tokens: i64,
    dedup_key: Option<String>,
}

/// The segment that marks a dedup key as scoped to one transcript file.
/// `tool_result_dedup_key` puts the session id — which is the transcript's
/// file stem — behind it.
const PATH_SCOPED_KEY_MARKER: &str = ":tool_result:";

/// Whether a dedup key this parser mints identifies its message by content
/// wherever that message happens to be written.
///
/// Assistant keys are `messageId:requestId` (or `message:{id}` when the
/// transcript recorded no request id). Both come straight out of the API
/// response, so the same turn replayed into a forked transcript keys
/// identically and the two copies collapse at the cross-file dedup.
/// Tool-result keys do not: they embed the session id, so the same tool result
/// under a new filename is a different key and both copies count.
///
/// Only globally stable keys may be carried across an in-place rewrite. A
/// retained path-scoped copy could never collapse against a live replay of
/// itself, so retaining one would double count its input tokens.
pub(crate) fn dedup_key_is_globally_stable(key: &str) -> bool {
    !key.contains(PATH_SCOPED_KEY_MARKER)
}

/// A tool_use id is only unique within the conversation that issued it, so the
/// key is deliberately scoped to the session. See `dedup_key_is_globally_stable`
/// for what that costs.
fn tool_result_dedup_key(client_id: &str, session_id: &str, usage_key: &str) -> String {
    // A host label is not a separate transcript namespace. The same tool
    // result can be written twice, with entrypoint present on only one copy.
    let source = if client_id == FIDARYN_CODE_CLIENT_ID {
        "claude"
    } else {
        client_id
    };
    format!("{source}{PATH_SCOPED_KEY_MARKER}{session_id}:{usage_key}")
}

struct ClaudeToolResultContext<'a> {
    entry: &'a ClaudeEntry,
    last_model: Option<&'a str>,
    last_provider_hint: Option<&'a str>,
    client_id: &'a str,
    default_provider_hint: Option<&'a str>,
    session_id: &'a str,
    fallback_timestamp: i64,
    workspace_key: Option<String>,
    workspace_label: Option<String>,
    sidechain_agent: Option<String>,
    /// A preceding local Claude Code notice used `<synthetic>` instead of an API
    /// model. A following tool result with no model cannot be attributed safely.
    suppress_unattributed: bool,
    /// Whether char-based token estimation may be used as a fallback when no
    /// explicit tool-result token count is present. Claude Code always passes
    /// `false`: API-reported assistant `input_tokens` already include prior
    /// tool_result text, so the char fallback double-counts (tokscale#1011).
    /// Explicit tool-result token metadata is still honored.
    allow_char_estimate: bool,
}

fn extract_claude_tool_result_message(
    line: &str,
    context: ClaudeToolResultContext<'_>,
) -> Option<UnifiedMessage> {
    let value: Value = serde_json::from_str(line).ok()?;
    let usage = extract_claude_tool_result_usage(&value, context.allow_char_estimate)?;

    let explicit_model = extract_claude_model(&value).or_else(|| {
        context
            .entry
            .message
            .as_ref()
            .and_then(|message| message.model.clone())
    });
    let record_provider_hint = extract_claude_provider(&value)
        .or_else(|| {
            context
                .entry
                .message
                .as_ref()
                .and_then(|message| message.provider_id.clone())
        })
        .or_else(|| context.entry.provider_id.clone());
    let raw_model = match explicit_model {
        Some(model) if is_claude_synthetic_placeholder_model(&model) => return None,
        Some(model) => model,
        // A provider alone cannot identify a billable model. Suppress every
        // model-less result after a local synthetic notice rather than emit
        // another unpriceable `provider/unknown` estimate.
        None if context.suppress_unattributed => return None,
        // A tool result inherits the preceding assistant model. That carrier can
        // still be Claude Code's local `<synthetic>` notice when the placeholder
        // arrived in a different transcript (a subagent sidechain resets the
        // per-file suppression flag), so re-check the inherited value instead of
        // trusting `suppress_unattributed` alone.
        //
        // Without this the row is emitted as `unknown/<synthetic>`. Production
        // passes `allow_char_estimate: false`, so it carries tokens only when
        // the tool result declared them explicitly; a text-only result yields
        // no usage and is dropped before reaching submission.
        //
        // What that costs depends on pricing coverage, and neither outcome is
        // the "aborts the whole submission" this comment once claimed:
        //   - dataset loaded but not covering the model — #1053 excludes the
        //     row with a named warning and submits the priced remainder, if any
        //   - no pricing dataset loaded at all — #1055 fails the submission
        // The first is a warning in a long run rather than a hard stop, so a
        // regression here is easy to miss. Keep the guard.
        None => match context.last_model {
            Some(model) if is_claude_synthetic_placeholder_model(model) => return None,
            Some(model) => model.to_string(),
            None => "unknown".to_string(),
        },
    };
    let provider_hint = record_provider_hint
        .clone()
        .or_else(|| context.last_provider_hint.map(str::to_string))
        .or_else(|| context.default_provider_hint.map(str::to_string));
    let billing_origin = if record_provider_hint.is_some() {
        super::BillingIdentityOrigin::ExplicitRecord
    } else {
        super::BillingIdentityOrigin::ExplicitSession
    };

    let provider_choice = claude_provider_choice(&raw_model, provider_hint.as_deref());
    let model = canonicalize_claude_model(&raw_model);
    let timestamp = parse_claude_entry_timestamp(context.entry.timestamp.as_deref())
        .or_else(|| extract_claude_timestamp(&value))
        .unwrap_or(context.fallback_timestamp);

    let mut message = UnifiedMessage::new_with_dedup(
        context.client_id,
        model,
        provider_choice.id,
        context.session_id,
        timestamp,
        TokenBreakdown {
            input: usage.input_tokens,
            output: 0,
            cache_read: 0,
            cache_write: 0,
            cache_write_1h: 0,
            reasoning: 0,
        },
        0.0,
        usage
            .dedup_key
            .map(|key| tool_result_dedup_key(context.client_id, context.session_id, &key)),
    )
    .with_billing(provider_hint.as_deref(), billing_origin)
    .with_pricing_model(&raw_model);
    message.message_count = 0;
    message.agent = context
        .sidechain_agent
        .map(crate::sessions::SharedStr::from);
    message.set_workspace(context.workspace_key, context.workspace_label);
    Some(message)
}

fn extract_claude_tool_result_usage(
    value: &Value,
    allow_char_estimate: bool,
) -> Option<ClaudeToolResultUsage> {
    let mut total_tokens = 0;
    let mut first_dedup_id: Option<String> = None;
    let mut seen_ids = HashSet::new();

    for tool_result in claude_tool_result_values(value) {
        let tool_result_id = extract_tool_result_id(tool_result);
        if let Some(id) = tool_result_id.as_ref() {
            if !seen_ids.insert(id.clone()) {
                continue;
            }
        }
        if first_dedup_id.is_none() {
            first_dedup_id = tool_result_id;
        }
        total_tokens +=
            extract_tool_result_input_tokens(tool_result, allow_char_estimate).unwrap_or(0);
    }

    if total_tokens <= 0 {
        return None;
    }

    Some(ClaudeToolResultUsage {
        input_tokens: total_tokens,
        dedup_key: first_dedup_id.map(|id| format!("tool_result:{id}")),
    })
}

fn claude_tool_result_values(value: &Value) -> Vec<&Value> {
    let mut results = Vec::new();

    if value
        .get("type")
        .and_then(|kind| kind.as_str())
        .is_some_and(|kind| kind == "tool_result")
    {
        results.push(value);
    }

    if let Some(tool_result) = value.get("tool_result") {
        results.push(tool_result);
    }

    if let Some(message_tool_result) = value
        .get("message")
        .and_then(|message| message.get("tool_result"))
    {
        results.push(message_tool_result);
    }

    if let Some(content) = value
        .get("message")
        .and_then(|message| message.get("content"))
        .or_else(|| value.get("content"))
    {
        collect_tool_result_blocks(content, &mut results);
    }

    results
}

fn collect_tool_result_blocks<'a>(value: &'a Value, results: &mut Vec<&'a Value>) {
    if let Some(blocks) = value.as_array() {
        for block in blocks {
            if block
                .get("type")
                .and_then(|kind| kind.as_str())
                .is_some_and(|kind| kind == "tool_result")
            {
                results.push(block);
            }
        }
    }
}

fn extract_tool_result_id(tool_result: &Value) -> Option<String> {
    extract_string(tool_result.get("tool_use_id"))
        .or_else(|| extract_string(tool_result.get("id")))
        .or_else(|| extract_string(tool_result.get("tool_result_id")))
}

fn extract_tool_result_input_tokens(tool_result: &Value, allow_char_estimate: bool) -> Option<i64> {
    explicit_tool_result_input_tokens(tool_result).or_else(|| {
        if !allow_char_estimate {
            return None;
        }
        let chars = tool_result_output_char_count(tool_result);
        (chars > 0).then(|| estimate_tokens(chars))
    })
}

fn explicit_tool_result_input_tokens(tool_result: &Value) -> Option<i64> {
    for candidate in [
        tool_result.get("input_tokens"),
        tool_result.get("token_count"),
        tool_result.get("tokens"),
        tool_result
            .get("usage")
            .and_then(|usage| usage.get("input_tokens")),
        tool_result
            .get("tool_output")
            .and_then(|tool_output| tool_output.get("input_tokens")),
        tool_result
            .get("tool_output")
            .and_then(|tool_output| tool_output.get("token_count")),
        tool_result
            .get("tool_output")
            .and_then(|tool_output| tool_output.get("tokens")),
        tool_result
            .get("tool_output")
            .and_then(|tool_output| tool_output.get("usage"))
            .and_then(|usage| usage.get("input_tokens")),
    ] {
        if let Some(tokens) = extract_i64(candidate) {
            return Some(tokens.max(0));
        }
    }
    None
}

fn tool_result_output_char_count(tool_result: &Value) -> usize {
    let mut chars = 0;

    if let Some(output) = tool_result
        .get("tool_output")
        .and_then(|tool_output| tool_output.get("output"))
        .and_then(|output| output.as_str())
    {
        chars += output.chars().count();
    }

    match tool_result.get("content") {
        Some(content) if content.is_string() => {
            chars += content
                .as_str()
                .map(str::chars)
                .map(Iterator::count)
                .unwrap_or(0);
        }
        Some(content) => {
            chars += tool_result_content_output_chars(content);
        }
        None => {}
    }

    chars
}

fn tool_result_content_output_chars(content: &Value) -> usize {
    content
        .as_array()
        .map(|blocks| {
            blocks
                .iter()
                .map(|block| {
                    block
                        .get("tool_output")
                        .and_then(|tool_output| tool_output.get("output"))
                        .and_then(|output| output.as_str())
                        .or_else(|| block.get("text").and_then(|text| text.as_str()))
                        .map(str::chars)
                        .map(Iterator::count)
                        .unwrap_or(0)
                })
                .sum()
        })
        .unwrap_or(0)
}

fn is_claude_synthetic_placeholder_model(model: &str) -> bool {
    model.trim().eq_ignore_ascii_case("<synthetic>")
}

/// Remove Claude Code's local `<synthetic>` placeholder rows from a cached
/// transcript. These notices are not API usage and old cache entries can
/// contain a tool-result char estimate attributed to the placeholder.
///
/// This lives with the parser rather than the cache so the sentinel definition
/// stays consistent between cold parsing and cache migration.
pub(crate) fn remove_synthetic_placeholder_messages(messages: &mut Vec<UnifiedMessage>) -> bool {
    let message_count = messages.len();
    messages.retain(|message| !is_claude_synthetic_placeholder_model(&message.model_id));
    messages.len() != message_count
}

fn canonicalize_claude_model(model: &str) -> String {
    pricing::aliases::resolve_alias(model)
        .unwrap_or(model)
        .to_string()
}

#[derive(Default, PartialEq)]
struct ClaudeHeadlessState {
    model: Option<String>,
    provider_id: Option<String>,
    input: i64,
    output: i64,
    cache_read: i64,
    cache_write: i64,
    cache_write_1h: i64,
    timestamp_ms: Option<i64>,
    /// A local Claude Code notice uses `<synthetic>` as its model. Ignore all
    /// stream deltas until its matching stop event so they cannot leak into the
    /// next real response.
    skipping_synthetic_stream: bool,
}

fn parse_claude_headless_json(
    path: &Path,
    session_id: &str,
    fallback_timestamp: i64,
    workspace_key: Option<String>,
    workspace_label: Option<String>,
    client_id: &str,
    default_provider_hint: Option<&str>,
) -> Vec<UnifiedMessage> {
    let Some(data) = read_file_or_none(path) else {
        return Vec::new();
    };

    let mut bytes = data;
    let value: Value = match simd_json::from_slice(&mut bytes) {
        Ok(v) => v,
        Err(_) => return Vec::new(),
    };

    let mut messages = Vec::with_capacity(1);
    if let Some(message) = extract_claude_headless_message(
        &value,
        session_id,
        fallback_timestamp,
        client_id,
        default_provider_hint,
    ) {
        let mut message = message;
        message.set_workspace(workspace_key, workspace_label);
        messages.push(message);
    }

    messages
}

fn process_claude_headless_line(
    line: &str,
    session_id: &str,
    state: &mut ClaudeHeadlessState,
    fallback_timestamp: i64,
    client_id: &str,
    default_provider_hint: Option<&str>,
) -> Option<UnifiedMessage> {
    let mut bytes = line.as_bytes().to_vec();
    let value: Value = simd_json::from_slice(&mut bytes).ok()?;

    let event_type = value.get("type").and_then(|val| val.as_str()).unwrap_or("");
    let mut completed_message: Option<UnifiedMessage> = None;

    match event_type {
        "message_start" => {
            if state.skipping_synthetic_stream {
                // A new start without a stop means the synthetic stream was
                // truncated. Its deltas must not survive into the new stream.
                *state = ClaudeHeadlessState::default();
            }
            completed_message = finalize_headless_state(
                state,
                session_id,
                fallback_timestamp,
                client_id,
                default_provider_hint,
            );

            let model = extract_claude_model(&value);
            if model
                .as_deref()
                .is_some_and(is_claude_synthetic_placeholder_model)
            {
                *state = ClaudeHeadlessState::default();
                state.skipping_synthetic_stream = true;
                return completed_message;
            }
            state.model = model;
            state.provider_id = extract_claude_provider(&value);
            state.timestamp_ms = extract_claude_timestamp(&value).or(state.timestamp_ms);
            if let Some(usage) = value
                .get("message")
                .and_then(|msg| msg.get("usage"))
                .or_else(|| value.get("usage"))
            {
                update_claude_usage(state, usage);
            }
        }
        "message_delta" => {
            if state.skipping_synthetic_stream {
                return None;
            }
            if let Some(usage) = value
                .get("usage")
                .or_else(|| value.get("delta").and_then(|delta| delta.get("usage")))
            {
                update_claude_usage(state, usage);
            }
        }
        "message_stop" => {
            if state.skipping_synthetic_stream {
                *state = ClaudeHeadlessState::default();
                return None;
            }
            completed_message = finalize_headless_state(
                state,
                session_id,
                fallback_timestamp,
                client_id,
                default_provider_hint,
            );
        }
        _ => {
            if let Some(message) = extract_claude_headless_message(
                &value,
                session_id,
                fallback_timestamp,
                client_id,
                default_provider_hint,
            ) {
                completed_message = Some(message);
            }
        }
    }

    completed_message
}

fn extract_claude_headless_message(
    value: &Value,
    session_id: &str,
    fallback_timestamp: i64,
    client_id: &str,
    default_provider_hint: Option<&str>,
) -> Option<UnifiedMessage> {
    let usage = value
        .get("usage")
        .or_else(|| value.get("message").and_then(|msg| msg.get("usage")))?;
    let raw_model = extract_claude_model(value)?;
    if is_claude_synthetic_placeholder_model(&raw_model) {
        return None;
    }
    let provider_hint = extract_claude_provider(value);
    let billing_provider = provider_hint.as_deref().or(default_provider_hint);
    let billing_origin = if provider_hint.is_some() {
        super::BillingIdentityOrigin::ExplicitRecord
    } else {
        super::BillingIdentityOrigin::ExplicitSession
    };
    let provider_id = claude_provider_id(&raw_model, billing_provider);
    let model = canonicalize_claude_model(&raw_model);
    let timestamp = extract_claude_timestamp(value).unwrap_or(fallback_timestamp);

    Some(
        UnifiedMessage::new(
            client_id,
            model,
            provider_id,
            session_id,
            timestamp,
            {
                let cache_write = extract_i64(usage.get("cache_creation_input_tokens"))
                    .unwrap_or(0)
                    .max(0);
                TokenBreakdown {
                    input: extract_i64(usage.get("input_tokens")).unwrap_or(0).max(0),
                    output: extract_i64(usage.get("output_tokens")).unwrap_or(0).max(0),
                    cache_read: extract_i64(usage.get("cache_read_input_tokens"))
                        .unwrap_or(0)
                        .max(0),
                    cache_write,
                    cache_write_1h: extract_cache_write_1h(usage).min(cache_write),
                    reasoning: 0,
                }
            },
            0.0,
        )
        .with_billing(billing_provider, billing_origin)
        .with_pricing_model(&raw_model),
    )
}

/// Internal Claude Code system/tool tags that should NOT be counted as human turns.
/// User prompts containing arbitrary HTML/XML (e.g. `<div>hello</div>`) are still
/// counted, only this narrow allowlist is excluded.
const CLAUDECODE_INTERNAL_USER_TAGS: &[&str] = &[
    "<local-command-stdout>",
    "<local-command-stderr>",
    "<command-name>",
    "<command-message>",
    "<system-reminder>",
    "<bash-input>",
    "<bash-stdout>",
    "<bash-stderr>",
];

/// Returns true if a `type: "user"` JSONL entry is genuine human input (not tool results or system messages).
fn is_human_turn(raw_line: &str) -> bool {
    if let Some(pos) = raw_line.find("\"content\":") {
        let after = &raw_line[pos + 10..];
        let after_trimmed = after.trim_start();
        if after_trimmed.starts_with('[') {
            return false;
        }
        if let Some(content_start) = after_trimmed.strip_prefix('"') {
            // Only filter out content that begins with a known internal tag.
            // Anything else (including `<div>`, `<table>`, etc. in genuine prompts)
            // is treated as a real human turn.
            for tag in CLAUDECODE_INTERNAL_USER_TAGS {
                if content_start.starts_with(tag) {
                    return false;
                }
            }
            return true;
        }
    }
    false
}

fn extract_claude_model(value: &Value) -> Option<String> {
    extract_string(value.get("model")).or_else(|| {
        value
            .get("message")
            .and_then(|msg| extract_string(msg.get("model")))
    })
}

fn extract_claude_provider(value: &Value) -> Option<String> {
    extract_string(value.get("providerId"))
        .or_else(|| extract_string(value.get("provider_id")))
        .or_else(|| extract_string(value.get("provider")))
        .or_else(|| {
            value.get("message").and_then(|msg| {
                extract_string(msg.get("providerId"))
                    .or_else(|| extract_string(msg.get("provider_id")))
                    .or_else(|| extract_string(msg.get("provider")))
            })
        })
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ClaudeProviderChoice {
    id: String,
    confidence: u8,
}

impl ClaudeProviderChoice {
    fn new(id: impl Into<String>, confidence: u8) -> Self {
        Self {
            id: id.into(),
            confidence,
        }
    }
}

const CLAUDE_PROVIDER_DEFAULT_CONFIDENCE: u8 = 1;
const CLAUDE_PROVIDER_INFERRED_CONFIDENCE: u8 = 2;
const CLAUDE_PROVIDER_EXPLICIT_CONFIDENCE: u8 = 3;

fn claude_provider_id(model: &str, provider_hint: Option<&str>) -> String {
    claude_provider_choice(model, provider_hint).id
}

fn claude_provider_choice_from_parts(
    model: Option<&str>,
    provider_hint: Option<&str>,
) -> Option<ClaudeProviderChoice> {
    match model {
        Some(model) => Some(claude_provider_choice(model, provider_hint)),
        None => claude_provider_choice_from_hint(None, provider_hint),
    }
}

fn claude_provider_choice(model: &str, provider_hint: Option<&str>) -> ClaudeProviderChoice {
    if let Some(choice) = claude_provider_choice_from_hint(Some(model), provider_hint) {
        return choice;
    }

    let inferred = provider_identity::inferred_provider_from_model(model);

    if let Some(provider) = provider_from_model_prefix(model) {
        return ClaudeProviderChoice::new(provider, CLAUDE_PROVIDER_EXPLICIT_CONFIDENCE);
    }

    if let Some(provider) = inferred {
        return ClaudeProviderChoice::new(provider, CLAUDE_PROVIDER_INFERRED_CONFIDENCE);
    }

    ClaudeProviderChoice::new("unknown", 0)
}

fn claude_provider_choice_from_hint(
    model: Option<&str>,
    provider_hint: Option<&str>,
) -> Option<ClaudeProviderChoice> {
    let hint = provider_hint.and_then(cc_mirror_provider_id)?;

    if hint == "anthropic" {
        if let Some(inferred_provider) =
            model.and_then(provider_identity::inferred_provider_from_model)
        {
            if inferred_provider != "anthropic" {
                return Some(ClaudeProviderChoice::new(
                    inferred_provider,
                    CLAUDE_PROVIDER_INFERRED_CONFIDENCE,
                ));
            }
        }
        return Some(ClaudeProviderChoice::new(
            hint,
            CLAUDE_PROVIDER_DEFAULT_CONFIDENCE,
        ));
    }

    Some(ClaudeProviderChoice::new(
        hint,
        CLAUDE_PROVIDER_EXPLICIT_CONFIDENCE,
    ))
}

fn update_claude_provider_id(
    existing: &mut crate::sessions::SharedStr,
    existing_confidence: &mut u8,
    candidate: ClaudeProviderChoice,
) {
    if candidate.confidence > *existing_confidence {
        *existing_confidence = candidate.confidence;
        *existing = crate::sessions::SharedStr::from(candidate.id);
    }
}

fn stored_claude_provider_confidence(provider_id: &str) -> u8 {
    match provider_identity::canonical_provider(provider_id) {
        None => 0,
        Some(provider) if provider == "anthropic" => CLAUDE_PROVIDER_DEFAULT_CONFIDENCE,
        Some(_) => CLAUDE_PROVIDER_INFERRED_CONFIDENCE,
    }
}

fn provider_from_model_prefix(model: &str) -> Option<String> {
    if model.trim().contains('/') {
        provider_identity::canonical_provider(model)
    } else {
        None
    }
}

fn extract_claude_timestamp(value: &Value) -> Option<i64> {
    value
        .get("timestamp")
        .or_else(|| value.get("created_at"))
        .or_else(|| value.get("message").and_then(|msg| msg.get("created_at")))
        .and_then(parse_timestamp_value)
}

fn update_claude_usage(state: &mut ClaudeHeadlessState, usage: &Value) {
    if let Some(input) = extract_i64(usage.get("input_tokens")) {
        state.input = state.input.max(input);
    }
    if let Some(output) = extract_i64(usage.get("output_tokens")) {
        state.output = state.output.max(output);
    }
    if let Some(cache_read) = extract_i64(usage.get("cache_read_input_tokens")) {
        state.cache_read = state.cache_read.max(cache_read);
    }
    if let Some(cache_write) = extract_i64(usage.get("cache_creation_input_tokens")) {
        state.cache_write = state.cache_write.max(cache_write);
    }
    state.cache_write_1h = state.cache_write_1h.max(extract_cache_write_1h(usage));
}

fn finalize_headless_state(
    state: &mut ClaudeHeadlessState,
    session_id: &str,
    fallback_timestamp: i64,
    client_id: &str,
    default_provider_hint: Option<&str>,
) -> Option<UnifiedMessage> {
    let raw_model = state.model.clone()?;
    if is_claude_synthetic_placeholder_model(&raw_model) {
        *state = ClaudeHeadlessState::default();
        return None;
    }
    let billing_provider = state.provider_id.as_deref().or(default_provider_hint);
    let billing_origin = if state.provider_id.is_some() {
        super::BillingIdentityOrigin::ExplicitRecord
    } else {
        super::BillingIdentityOrigin::ExplicitSession
    };
    let provider_id = claude_provider_id(&raw_model, billing_provider);
    let model = canonicalize_claude_model(&raw_model);
    let timestamp = state.timestamp_ms.unwrap_or(fallback_timestamp);
    if state.input == 0 && state.output == 0 && state.cache_read == 0 && state.cache_write == 0 {
        *state = ClaudeHeadlessState::default();
        return None;
    }

    let message = UnifiedMessage::new(
        client_id,
        model,
        provider_id,
        session_id,
        timestamp,
        TokenBreakdown {
            input: state.input.max(0),
            output: state.output.max(0),
            cache_read: state.cache_read.max(0),
            cache_write: state.cache_write.max(0),
            cache_write_1h: state.cache_write_1h.max(0).min(state.cache_write.max(0)),
            reasoning: 0,
        },
        0.0,
    )
    .with_billing(billing_provider, billing_origin)
    .with_pricing_model(&raw_model);

    *state = ClaudeHeadlessState::default();
    Some(message)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paths::json_path_literal;
    use std::io::Write;
    use tempfile::{NamedTempFile, TempDir};

    #[test]
    fn compressed_transcript_reader_enforces_total_limit() {
        for (data, is_valid) in [(&b"a\nb"[..], true), (&b"a\nb\n"[..], false)] {
            let mut reader = ClaudeArchiveReader {
                decoder: data,
                remaining_bytes: 3,
            };
            let mut output = Vec::new();
            let result = reader.read_to_end(&mut output);
            if is_valid {
                assert_eq!(result.unwrap(), 3);
                assert_eq!(output, data);
            } else {
                assert_eq!(result.unwrap_err().kind(), io::ErrorKind::InvalidData);
            }
        }
    }

    #[test]
    fn compressed_transcript_line_limit_recovers_across_chunks() {
        for capacity in [1, 32] {
            let mut reader = BufReader::with_capacity(capacity, &b"one\noversized\nlast"[..]);
            let mut line = Vec::new();
            assert_eq!(
                read_transcript_line(&mut reader, &mut line, Some(4)).unwrap(),
                4
            );
            assert_eq!(line, b"one\n");
            line.clear();
            assert_eq!(
                read_transcript_line(&mut reader, &mut line, Some(4)).unwrap(),
                10
            );
            assert!(line.is_empty());
            assert_eq!(
                read_transcript_line(&mut reader, &mut line, Some(4)).unwrap(),
                4
            );
            assert_eq!(line, b"last");
        }
    }

    #[test]
    fn compressed_transcript_keeps_usage_around_an_oversized_record() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("conversation.jsonl.zst");
        let mut archive = zstd::Encoder::new(std::fs::File::create(&path).unwrap(), 0).unwrap();
        let first = r#"{"type":"assistant","timestamp":"2026-09-21T10:00:00Z","message":{"model":"claude-sonnet-4-5","usage":{"input_tokens":100,"output_tokens":50}}}"#;
        let last = r#"{"type":"assistant","timestamp":"2026-09-21T10:00:01Z","message":{"model":"claude-sonnet-4-5","usage":{"input_tokens":40,"output_tokens":10}}}"#;
        writeln!(archive, "{first}").unwrap();
        write!(archive, r#"{{"type":"user","message":{{"content":""#).unwrap();
        io::copy(
            &mut io::repeat(b'x').take(MAX_CLAUDE_ARCHIVE_LINE_BYTES as u64),
            &mut archive,
        )
        .unwrap();
        writeln!(archive, "\"}}}}").unwrap();
        writeln!(archive, "{last}").unwrap();
        archive.finish().unwrap();

        let parsed = parse_claude_file_with_checkpoint(&path, None);
        assert_eq!(parsed.messages.len(), 2);
        assert_eq!(parsed.messages[0].tokens.output, 50);
        assert_eq!(parsed.messages[1].tokens.output, 10);
        assert!(parsed.cacheable);

        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        file.write_all(b"not a zstd frame").unwrap();
        drop(file);
        let corrupt = parse_claude_file_with_checkpoint(&path, None);
        assert!(corrupt.messages.is_empty());
        assert!(!corrupt.cacheable);
    }

    #[test]
    fn rows_keep_the_last_entry_uuid_of_their_turn() {
        use crate::sessions::ClaudeEntryUuid;
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("session.jsonl");
        let lines = [
            r#"{"type":"user","uuid":"u-1","timestamp":"2026-09-21T10:00:00.000Z","message":{"role":"user","content":"hi"}}"#,
            // One response written as two content-block entries.
            r#"{"type":"assistant","uuid":"aaaaaaaa-0000-4000-8000-000000000001","timestamp":"2026-09-21T10:00:01.000Z","requestId":"req_a","message":{"id":"msg_a","model":"claude-sonnet-4-5","content":[{"type":"thinking","thinking":"x"}],"usage":{"input_tokens":10,"output_tokens":1}}}"#,
            r#"{"type":"assistant","uuid":"aaaaaaaa-0000-4000-8000-000000000002","timestamp":"2026-09-21T10:00:02.000Z","requestId":"req_a","message":{"id":"msg_a","model":"claude-sonnet-4-5","content":[{"type":"text","text":"ok"}],"usage":{"input_tokens":10,"output_tokens":5}}}"#,
            r#"{"type":"user","uuid":"u-2","timestamp":"2026-09-21T10:01:00.000Z","message":{"role":"user","content":"again"}}"#,
            // A notice in the next turn must not move the previous turn's row.
            r#"{"type":"assistant","uuid":"aaaaaaaa-0000-4000-8000-000000000003","timestamp":"2026-09-21T10:01:01.000Z","message":{"id":"msg_s","model":"<synthetic>","content":[{"type":"text","text":"No response requested."}],"usage":{"input_tokens":0,"output_tokens":0}}}"#,
            r#"{"type":"assistant","timestamp":"2026-09-21T10:01:02.000Z","requestId":"req_b","message":{"id":"msg_b","model":"claude-sonnet-4-5","content":[{"type":"text","text":"ok"}],"usage":{"input_tokens":20,"output_tokens":2}}}"#,
        ];
        std::fs::write(&path, lines.join("\n") + "\n").unwrap();
        let messages = parse_claude_file_with_home(&path, None);
        let by_key: HashMap<_, _> = messages
            .iter()
            .map(|message| {
                (
                    message.dedup_key.clone().unwrap(),
                    message.claude_entry_uuid,
                )
            })
            .collect();
        assert_eq!(
            by_key["msg_a:req_a"],
            ClaudeEntryUuid::from_entry_uuid("aaaaaaaa-0000-4000-8000-000000000002")
        );
        assert_eq!(
            by_key["msg_b:req_b"],
            ClaudeEntryUuid::Absent,
            "no entry uuid"
        );
        assert_eq!(
            ClaudeEntryUuid::from_entry_uuid("AAAAAAAA-0000-4000-8000-000000000002"),
            ClaudeEntryUuid::from_entry_uuid("aaaaaaaa-0000-4000-8000-000000000002"),
            "hex case does not change the identity"
        );
        assert_ne!(
            ClaudeEntryUuid::from_entry_uuid("not-a-uuid"),
            ClaudeEntryUuid::from_entry_uuid("not-a-uuid-2")
        );
    }

    #[test]
    fn resumed_parse_moves_the_open_turn_row_like_a_full_parse() {
        use crate::sessions::ClaudeEntryUuid;
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("session.jsonl");
        let prefix = concat!(
            r#"{"type":"user","uuid":"u-1","timestamp":"2026-09-21T10:00:00.000Z","message":{"role":"user","content":"hi"}}"#,
            "\n",
            r#"{"type":"assistant","uuid":"bbbbbbbb-0000-4000-8000-000000000001","timestamp":"2026-09-21T10:00:01.000Z","requestId":"req_a","message":{"id":"msg_a","model":"claude-sonnet-4-5","content":[{"type":"text","text":"ok"}],"usage":{"input_tokens":10,"output_tokens":5}}}"#,
            "\n",
        );
        // Written after the checkpoint, still in the same user turn.
        let notice = concat!(
            r#"{"type":"assistant","uuid":"bbbbbbbb-0000-4000-8000-000000000002","timestamp":"2026-09-21T10:00:02.000Z","message":{"id":"msg_s","model":"<synthetic>","content":[{"type":"text","text":"No response requested."}],"usage":{"input_tokens":0,"output_tokens":0}}}"#,
            "\n",
        );
        std::fs::write(&path, prefix).unwrap();
        let first = parse_claude_file_with_checkpoint(&path, None);
        let checkpoint = first.checkpoint.expect("a complete line checkpoints");
        std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(notice.as_bytes())
            .unwrap();
        let resumed = resume_claude_file(&path, None, &checkpoint, &first.messages)
            .expect("an appended file resumes");
        let full = parse_claude_file_with_checkpoint(&path, None);
        assert_eq!(
            resumed.messages[0].claude_entry_uuid,
            ClaudeEntryUuid::from_entry_uuid("bbbbbbbb-0000-4000-8000-000000000002")
        );
        assert_eq!(resumed.messages, full.messages);
    }

    #[test]
    fn is_human_turn_counts_html_user_prompt() {
        let line = r#"{"type":"user","message":{"content":"<div>hello</div>"}}"#;
        assert!(is_human_turn(line));
    }

    #[test]
    fn is_human_turn_skips_internal_tool_tags() {
        for tag in CLAUDECODE_INTERNAL_USER_TAGS {
            let line =
                format!(r#"{{"type":"user","message":{{"content":"{tag}some output</...>"}}}}"#);
            assert!(
                !is_human_turn(&line),
                "expected tag {tag} to be filtered as non-human"
            );
        }
    }

    #[test]
    fn is_human_turn_skips_array_content() {
        let line = r#"{"type":"user","message":{"content":[{"type":"tool_result"}]}}"#;
        assert!(!is_human_turn(line));
    }

    #[test]
    fn parent_probe_resolves_first_row_marker_under_tiny_budget() {
        let session_id = "11111111-2222-3333-4444-555555555555";
        let content =
            format!("{{\"isSidechain\":true,\"sessionId\":\"{session_id}\",\"type\":\"user\"}}\n");
        let (_dir, path) = create_project_file(&content, "proj", "agent-abc.jsonl");

        // The current row is always parsed in full, so a first-row marker is
        // found even with a probe budget smaller than the row itself.
        let candidates = parent_session_paths_for_cache_bounded(&path, 8);
        assert!(candidates.iter().any(|candidate| {
            candidate.file_name().and_then(|name| name.to_str())
                == Some("11111111-2222-3333-4444-555555555555.jsonl")
        }));
    }

    #[test]
    fn parent_probe_stops_at_byte_cap_for_late_marker() {
        let session_id = "11111111-2222-3333-4444-555555555555";
        let mut content = String::new();
        while content.len() < 4096 {
            content.push_str("{\"type\":\"summary\",\"isSidechain\":false}\n");
        }
        content.push_str(&format!(
            "{{\"isSidechain\":true,\"sessionId\":\"{session_id}\",\"type\":\"user\"}}\n"
        ));
        let (_dir, path) = create_project_file(&content, "proj", "agent-late.jsonl");

        // A budget smaller than the marker's offset gives up before reaching it.
        assert!(parent_session_paths_for_cache_bounded(&path, 1024).is_empty());
        // An ample budget still finds it — the cap only bounds marker-less scans.
        assert!(!parent_session_paths_for_cache_bounded(&path, 1024 * 1024).is_empty());
    }

    fn create_test_file(content: &str) -> NamedTempFile {
        let mut file = NamedTempFile::new().unwrap();
        file.write_all(content.as_bytes()).unwrap();
        file.flush().unwrap();
        file
    }

    fn create_project_file(
        content: &str,
        project: &str,
        filename: &str,
    ) -> (TempDir, std::path::PathBuf) {
        let temp_dir = tempfile::tempdir().unwrap();
        let path = temp_dir
            .path()
            .join(".claude")
            .join("projects")
            .join(project)
            .join(filename);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, content).unwrap();
        (temp_dir, path)
    }

    fn create_cc_mirror_project_file(
        content: &str,
        variant: &str,
        provider: &str,
        project: &str,
        filename: &str,
    ) -> (TempDir, std::path::PathBuf) {
        let temp_dir = tempfile::tempdir().unwrap();
        let variant_dir = temp_dir.path().join(".cc-mirror").join(variant);
        let config_dir = variant_dir.join("config");
        let path = config_dir.join("projects").join(project).join(filename);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            variant_dir.join("variant.json"),
            format!(
                r#"{{"name":"{variant}","provider":"{provider}","configDir":{}}}"#,
                json_path_literal(&config_dir)
            ),
        )
        .unwrap();
        std::fs::write(&path, content).unwrap();
        (temp_dir, path)
    }

    fn create_transcript_file(content: &str, filename: &str) -> (TempDir, std::path::PathBuf) {
        let temp_dir = tempfile::tempdir().unwrap();
        let path = temp_dir
            .path()
            .join(".claude")
            .join("transcripts")
            .join(filename);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, content).unwrap();
        (temp_dir, path)
    }

    #[test]
    fn test_cache_creation_splits_5m_and_1h_cache_writes() {
        let content = r#"{"type":"assistant","timestamp":"2026-09-21T10:00:00.000Z","requestId":"req_5m","sessionId":"repro","message":{"id":"msg_5m","role":"assistant","model":"claude-fable-5-1","usage":{"input_tokens":0,"output_tokens":0,"cache_read_input_tokens":0,"cache_creation_input_tokens":100000,"cache_creation":{"ephemeral_5m_input_tokens":100000,"ephemeral_1h_input_tokens":0}}}}
{"type":"assistant","timestamp":"2026-09-21T10:00:01.000Z","requestId":"req_1h","sessionId":"repro","message":{"id":"msg_1h","role":"assistant","model":"claude-fable-5-1","usage":{"input_tokens":0,"output_tokens":0,"cache_read_input_tokens":0,"cache_creation_input_tokens":100000,"cache_creation":{"ephemeral_5m_input_tokens":0,"ephemeral_1h_input_tokens":100000}}}}"#;

        let file = create_test_file(content);
        let messages = parse_claude_file(file.path());

        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0].tokens.cache_write, 100000);
        assert_eq!(messages[0].tokens.cache_write_1h, 0);
        assert_eq!(messages[1].tokens.cache_write, 100000);
        assert_eq!(messages[1].tokens.cache_write_1h, 100000);

        let total_cache_write: i64 = messages.iter().map(|m| m.tokens.cache_write).sum();
        let total_cache_write_1h: i64 = messages.iter().map(|m| m.tokens.cache_write_1h).sum();
        assert_eq!(total_cache_write, 200000);
        assert_eq!(total_cache_write_1h, 100000);
    }

    #[test]
    fn test_cache_creation_absent_yields_zero_1h_split() {
        let content = r#"{"type":"assistant","timestamp":"2024-12-01T10:00:00.000Z","requestId":"req_001","message":{"id":"msg_001","model":"claude-3-5-sonnet","usage":{"input_tokens":100,"output_tokens":50,"cache_read_input_tokens":10,"cache_creation_input_tokens":5}}}"#;

        let file = create_test_file(content);
        let messages = parse_claude_file(file.path());

        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].tokens.cache_write, 5);
        assert_eq!(messages[0].tokens.cache_write_1h, 0);
    }

    #[test]
    fn test_fidaryn_code_entrypoint_is_its_own_client() {
        let content = r#"{"type":"user","entrypoint":"fidaryn-code","timestamp":"2026-11-01T10:00:00.000Z","sessionId":"s1","message":{"role":"user","content":"hi"}}
{"type":"assistant","entrypoint":"fidaryn-code","timestamp":"2026-11-01T10:00:01.000Z","requestId":"req_f","sessionId":"s1","message":{"id":"msg_f","role":"assistant","model":"claude-sonnet-4-5","usage":{"input_tokens":100,"output_tokens":50}}}
{"type":"assistant","entrypoint":"cli","timestamp":"2026-11-01T10:00:02.000Z","requestId":"req_c","sessionId":"s1","message":{"id":"msg_c","role":"assistant","model":"claude-sonnet-4-5","usage":{"input_tokens":10,"output_tokens":5}}}
{"type":"assistant","timestamp":"2026-11-01T10:00:03.000Z","requestId":"req_n","sessionId":"s1","message":{"id":"msg_n","role":"assistant","model":"claude-sonnet-4-5","usage":{"input_tokens":1,"output_tokens":1}}}"#;
        let (_dir, path) = create_project_file(content, "proj", "s1.jsonl");

        let messages = parse_claude_file(&path);

        let clients: Vec<_> = messages.iter().map(|m| m.client.as_str()).collect();
        assert_eq!(clients, ["fidaryn-code", "claude", "claude"]);
        assert_eq!(messages[0].tokens.input, 100);
    }

    #[test]
    fn test_fidaryn_duplicate_updates_an_advisor_omitted_by_the_tagged_copy() {
        let plain = r#"{"type":"assistant","timestamp":"2026-11-01T10:00:00Z","requestId":"req_a","message":{"id":"msg_a","model":"claude-sonnet-4-5","usage":{"input_tokens":100,"output_tokens":50,"iterations":[{"type":"advisor_message","model":"claude-fable-5-1","input_tokens":20,"output_tokens":10}]}}}"#;
        let tagged = r#"{"type":"assistant","entrypoint":"fidaryn-code","timestamp":"2026-11-01T10:00:00Z","requestId":"req_a","message":{"id":"msg_a","model":"claude-sonnet-4-5","usage":{"input_tokens":100,"output_tokens":50}}}"#;
        for content in [
            format!("{plain}\n{tagged}\n"),
            format!("{tagged}\n{plain}\n"),
        ] {
            let (_dir, path) = create_project_file(&content, "proj", "s1.jsonl");
            let messages = parse_claude_file(&path);
            assert_eq!(messages.len(), 2);
            assert!(messages.iter().all(|row| row.client == "fidaryn-code"));
            assert_eq!(
                messages.iter().map(|row| row.tokens.total()).sum::<i64>(),
                180
            );
        }
    }

    #[test]
    fn test_fidaryn_code_entrypoint_does_not_claim_cc_mirror_variants() {
        let content = r#"{"type":"assistant","entrypoint":"fidaryn-code","timestamp":"2026-11-01T10:00:01.000Z","requestId":"req_f","sessionId":"s1","message":{"id":"msg_f","role":"assistant","model":"claude-sonnet-4-5","usage":{"input_tokens":100,"output_tokens":50}}}"#;
        let (dir, path) =
            create_cc_mirror_project_file(content, "kimi-code", "kimi", "proj", "s1.jsonl");

        let messages = parse_claude_file_with_home(&path, Some(dir.path()));

        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].client, "cc-mirror/kimi-code");
    }

    #[test]
    fn test_1h_split_before_the_summed_total_survives_duplicate_assembly() {
        // A streaming snapshot can record the nested cache_creation split
        // before the summed cache_creation_input_tokens arrives on the
        // duplicate completion event. Clamping at construction lost the split;
        // the clamp belongs after duplicate assembly.
        let split_first = r#"{"type":"assistant","timestamp":"2026-09-21T10:00:00.000Z","requestId":"req_split","sessionId":"repro","message":{"id":"msg_split","role":"assistant","model":"claude-fable-5-1","usage":{"input_tokens":0,"output_tokens":0,"cache_read_input_tokens":0,"cache_creation":{"ephemeral_5m_input_tokens":0,"ephemeral_1h_input_tokens":100000}}}}
{"type":"assistant","timestamp":"2026-09-21T10:00:01.000Z","requestId":"req_split","sessionId":"repro","message":{"id":"msg_split","role":"assistant","model":"claude-fable-5-1","usage":{"input_tokens":0,"output_tokens":0,"cache_read_input_tokens":0,"cache_creation_input_tokens":100000}}}"#;
        let file = create_test_file(split_first);
        let messages = parse_claude_file(file.path());
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].tokens.cache_write, 100000);
        assert_eq!(messages[0].tokens.cache_write_1h, 100000);

        let total_first = r#"{"type":"assistant","timestamp":"2026-09-21T10:00:00.000Z","requestId":"req_total","sessionId":"repro","message":{"id":"msg_total","role":"assistant","model":"claude-fable-5-1","usage":{"input_tokens":0,"output_tokens":0,"cache_read_input_tokens":0,"cache_creation_input_tokens":100000}}}
{"type":"assistant","timestamp":"2026-09-21T10:00:01.000Z","requestId":"req_total","sessionId":"repro","message":{"id":"msg_total","role":"assistant","model":"claude-fable-5-1","usage":{"input_tokens":0,"output_tokens":0,"cache_read_input_tokens":0,"cache_creation":{"ephemeral_5m_input_tokens":0,"ephemeral_1h_input_tokens":100000}}}}"#;
        let file = create_test_file(total_first);
        let messages = parse_claude_file(file.path());
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].tokens.cache_write, 100000);
        assert_eq!(messages[0].tokens.cache_write_1h, 100000);
    }

    #[test]
    fn test_deduplication_skips_duplicate_entries() {
        let content = r#"{"type":"assistant","timestamp":"2024-12-01T10:00:00.000Z","requestId":"req_001","message":{"id":"msg_001","model":"claude-3-5-sonnet","usage":{"input_tokens":100,"output_tokens":50}}}
{"type":"assistant","timestamp":"2024-12-01T10:00:01.000Z","requestId":"req_001","message":{"id":"msg_001","model":"claude-3-5-sonnet","usage":{"input_tokens":100,"output_tokens":50}}}
{"type":"assistant","timestamp":"2024-12-01T10:00:02.000Z","requestId":"req_002","message":{"id":"msg_002","model":"claude-3-5-sonnet","usage":{"input_tokens":200,"output_tokens":100}}}"#;

        let file = create_test_file(content);
        let messages = parse_claude_file(file.path());

        assert_eq!(
            messages.len(),
            2,
            "Should deduplicate to 2 messages (first duplicate skipped)"
        );
        assert_eq!(messages[0].tokens.input, 100);
        assert_eq!(messages[1].tokens.input, 200);
    }

    #[test]
    fn test_parse_cc_mirror_claude_variant_attributes_client_provider_and_workspace() {
        let content = r#"{"type":"assistant","timestamp":"2024-12-01T10:00:00.000Z","requestId":"req_001","message":{"id":"msg_001","model":"claude-3-5-sonnet","usage":{"input_tokens":100,"output_tokens":50,"cache_read_input_tokens":10,"cache_creation_input_tokens":5}}}"#;

        let (_temp_dir, path) = create_cc_mirror_project_file(
            content,
            "zai-worker",
            "zai",
            "-Users-example-work",
            "session.jsonl",
        );

        let messages = parse_claude_file(&path);

        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].client, "cc-mirror/zai-worker");
        assert_eq!(messages[0].provider_id, "zai");
        assert_eq!(messages[0].model_id, "claude-3-5-sonnet");
        assert_eq!(messages[0].tokens.input, 100);
        assert_eq!(messages[0].tokens.output, 50);
        assert_eq!(messages[0].tokens.cache_read, 10);
        assert_eq!(messages[0].tokens.cache_write, 5);
        assert_eq!(
            messages[0].workspace_key.as_deref(),
            Some("-Users-example-work")
        );
        assert_eq!(
            messages[0].workspace_label.as_deref(),
            Some("-Users-example-work")
        );
    }

    #[test]
    fn test_cc_mirror_variant_client_segment_is_submit_safe() {
        assert_eq!(sanitize_cc_mirror_segment(" zaicc "), "zaicc");
        assert_eq!(sanitize_cc_mirror_segment("../Zai CC!"), "zai-cc");
        assert_eq!(sanitize_cc_mirror_segment("..."), "variant");
        assert_eq!(sanitize_cc_mirror_segment(&"a".repeat(120)).len(), 96);
    }

    #[test]
    fn test_deduplication_keeps_max_output_for_streaming_duplicates() {
        // CC streaming writes the same messageId:requestId multiple times.
        // The first entry has a partial output_tokens count; the last has the
        // final (largest) count. We must keep the entry with the highest
        // output_tokens, not the first-seen entry.
        let content = r#"{"type":"assistant","timestamp":"2024-12-01T10:00:00.000Z","requestId":"req_001","message":{"id":"msg_001","model":"claude-3-5-sonnet","usage":{"input_tokens":10,"output_tokens":31}}}
{"type":"assistant","timestamp":"2024-12-01T10:00:00.100Z","requestId":"req_001","message":{"id":"msg_001","model":"claude-3-5-sonnet","usage":{"input_tokens":10,"output_tokens":31}}}
{"type":"assistant","timestamp":"2024-12-01T10:00:00.200Z","requestId":"req_001","message":{"id":"msg_001","model":"claude-3-5-sonnet","usage":{"input_tokens":10,"output_tokens":300}}}"#;

        let file = create_test_file(content);
        let messages = parse_claude_file(file.path());

        assert_eq!(
            messages.len(),
            1,
            "Streaming duplicates should collapse to one entry"
        );
        assert_eq!(
            messages[0].tokens.output, 300,
            "Should keep the max output_tokens"
        );
        assert_eq!(messages[0].tokens.input, 10);
    }

    #[test]
    fn test_deduplication_per_field_max_not_just_output() {
        // Later entry has same output but higher input - should still update input
        let content = r#"{"type":"assistant","timestamp":"2024-12-01T10:00:00.000Z","requestId":"req_001","message":{"id":"msg_001","model":"claude-3-5-sonnet","usage":{"input_tokens":10,"output_tokens":100,"cache_read_input_tokens":5}}}
{"type":"assistant","timestamp":"2024-12-01T10:00:00.100Z","requestId":"req_001","message":{"id":"msg_001","model":"claude-3-5-sonnet","usage":{"input_tokens":50,"output_tokens":100,"cache_read_input_tokens":20}}}"#;

        let file = create_test_file(content);
        let messages = parse_claude_file(file.path());

        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].tokens.output, 100);
        assert_eq!(
            messages[0].tokens.input, 50,
            "Should keep max input even if output unchanged"
        );
        assert_eq!(
            messages[0].tokens.cache_read, 20,
            "Should keep max cache_read even if output unchanged"
        );
    }

    #[test]
    fn test_deduplication_higher_first_lower_later() {
        // First entry has higher output than later - should keep first's higher values
        let content = r#"{"type":"assistant","timestamp":"2024-12-01T10:00:00.000Z","requestId":"req_001","message":{"id":"msg_001","model":"claude-3-5-sonnet","usage":{"input_tokens":100,"output_tokens":500}}}
{"type":"assistant","timestamp":"2024-12-01T10:00:00.100Z","requestId":"req_001","message":{"id":"msg_001","model":"claude-3-5-sonnet","usage":{"input_tokens":10,"output_tokens":100}}}"#;

        let file = create_test_file(content);
        let messages = parse_claude_file(file.path());

        assert_eq!(messages.len(), 1);
        assert_eq!(
            messages[0].tokens.output, 500,
            "Should keep max output (first entry)"
        );
        assert_eq!(
            messages[0].tokens.input, 100,
            "Should keep max input (first entry)"
        );
    }

    #[test]
    fn test_deduplication_promotes_provider_hint_from_later_duplicate() {
        let content = r#"{"type":"assistant","timestamp":"2024-12-01T10:00:00.000Z","requestId":"req_001","message":{"id":"msg_001","model":"claude-3-5-sonnet","usage":{"input_tokens":100,"output_tokens":50}}}
{"type":"assistant","timestamp":"2024-12-01T10:00:00.100Z","requestId":"req_001","message":{"id":"msg_001","provider":"openrouter/anthropic","model":"claude-3-5-sonnet","usage":{"input_tokens":120,"output_tokens":75}}}"#;

        let file = create_test_file(content);
        let messages = parse_claude_file(file.path());

        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].provider_id, "openrouter");
        assert_eq!(messages[0].tokens.input, 120);
        assert_eq!(messages[0].tokens.output, 75);
    }

    #[test]
    fn test_deduplication_promotes_provider_hint_without_later_model() {
        let content = r#"{"type":"assistant","timestamp":"2024-12-01T10:00:00.000Z","requestId":"req_001","message":{"id":"msg_001","model":"claude-3-5-sonnet","usage":{"input_tokens":100,"output_tokens":50}}}
{"type":"assistant","provider":"openrouter/anthropic","timestamp":"2024-12-01T10:00:00.100Z","requestId":"req_001","message":{"id":"msg_001","usage":{"input_tokens":120,"output_tokens":75}}}"#;

        let file = create_test_file(content);
        let messages = parse_claude_file(file.path());

        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].provider_id, "openrouter");
        assert_eq!(messages[0].tokens.input, 120);
        assert_eq!(messages[0].tokens.output, 75);
    }

    #[test]
    fn test_deduplication_preserves_explicit_provider_against_later_inference() {
        let content = r#"{"type":"assistant","timestamp":"2024-12-01T10:00:00.000Z","requestId":"req_001","message":{"id":"msg_001","provider":"openrouter/anthropic","model":"claude-3-5-sonnet","usage":{"input_tokens":100,"output_tokens":50}}}
{"type":"assistant","timestamp":"2024-12-01T10:00:00.100Z","requestId":"req_001","message":{"id":"msg_001","model":"claude-3-5-sonnet","usage":{"input_tokens":120,"output_tokens":75}}}"#;

        let file = create_test_file(content);
        let messages = parse_claude_file(file.path());

        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].provider_id, "openrouter");
        assert_eq!(messages[0].tokens.input, 120);
        assert_eq!(messages[0].tokens.output, 75);
    }

    #[test]
    fn test_deduplication_skips_model_none_without_stale_index() {
        // First entry has id+requestId+usage but model=null → skipped, no push.
        // Second entry is a valid duplicate. Must not panic on stale index.
        let content = r#"{"type":"assistant","timestamp":"2024-12-01T10:00:00.000Z","requestId":"req_001","message":{"id":"msg_001","usage":{"input_tokens":10,"output_tokens":50}}}
{"type":"assistant","timestamp":"2024-12-01T10:00:00.100Z","requestId":"req_001","message":{"id":"msg_001","model":"claude-3-5-sonnet","usage":{"input_tokens":10,"output_tokens":100}}}"#;

        let file = create_test_file(content);
        let messages = parse_claude_file(file.path());

        assert_eq!(
            messages.len(),
            1,
            "Only the entry with model should be kept"
        );
        assert_eq!(messages[0].tokens.output, 100);
    }

    #[test]
    fn test_deduplication_allows_same_message_different_request() {
        let content = r#"{"type":"assistant","timestamp":"2024-12-01T10:00:00.000Z","requestId":"req_001","message":{"id":"msg_001","model":"claude-3-5-sonnet","usage":{"input_tokens":100,"output_tokens":50}}}
{"type":"assistant","timestamp":"2024-12-01T10:00:01.000Z","requestId":"req_002","message":{"id":"msg_001","model":"claude-3-5-sonnet","usage":{"input_tokens":150,"output_tokens":75}}}"#;

        let file = create_test_file(content);
        let messages = parse_claude_file(file.path());

        assert_eq!(
            messages.len(),
            2,
            "Different requestId should not be deduplicated"
        );
    }

    #[test]
    fn test_deduplication_uses_message_id_without_request_id_and_keeps_final_duration() {
        let content = r#"{"type":"user","timestamp":"2024-12-01T10:00:00.000Z","message":{"content":"Hello"}}
{"type":"assistant","timestamp":"2024-12-01T10:00:01.000Z","message":{"id":"msg_stream","model":"claude-3-5-sonnet","usage":{"input_tokens":10,"output_tokens":25}}}
{"type":"assistant","timestamp":"2024-12-01T10:00:03.500Z","message":{"id":"msg_stream","model":"claude-3-5-sonnet","usage":{"input_tokens":10,"output_tokens":250}}}"#;

        let file = create_test_file(content);
        let messages = parse_claude_file(file.path());

        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].tokens.output, 250);
        assert_eq!(messages[0].timestamp, 1_733_047_200_000);
        assert_eq!(messages[0].duration_ms, Some(3500));
        assert_eq!(messages[0].dedup_key.as_deref(), Some("message:msg_stream"));
    }

    #[test]
    fn test_dedup_merge_duration_is_monotonic_across_out_of_order_duplicates() {
        // Regression: several streaming duplicates of one message can be
        // processed out of order (e.g. a late-arriving chunk carrying an
        // earlier completion timestamp than one already merged). The start
        // anchor (existing.timestamp) must survive every merge, and
        // duration_ms must never shrink below a value already established by
        // an earlier-processed duplicate — it must track the latest
        // (largest) end timestamp seen so far.
        let content = r#"{"type":"user","timestamp":"2024-12-01T10:00:00.000Z","message":{"content":"Hello"}}
{"type":"assistant","timestamp":"2024-12-01T10:00:01.000Z","requestId":"req_multi","message":{"id":"msg_multi","model":"claude-3-5-sonnet","usage":{"input_tokens":10,"output_tokens":30}}}
{"type":"assistant","timestamp":"2024-12-01T10:00:05.000Z","requestId":"req_multi","message":{"id":"msg_multi","model":"claude-3-5-sonnet","usage":{"input_tokens":10,"output_tokens":100}}}
{"type":"assistant","timestamp":"2024-12-01T10:00:02.000Z","requestId":"req_multi","message":{"id":"msg_multi","model":"claude-3-5-sonnet","usage":{"input_tokens":10,"output_tokens":50}}}
{"type":"assistant","timestamp":"2024-12-01T10:00:07.000Z","requestId":"req_multi","message":{"id":"msg_multi","model":"claude-3-5-sonnet","usage":{"input_tokens":10,"output_tokens":200}}}"#;

        let file = create_test_file(content);
        let messages = parse_claude_file(file.path());

        assert_eq!(
            messages.len(),
            1,
            "all streaming duplicates should collapse to one message"
        );
        assert_eq!(
            messages[0].timestamp, 1_733_047_200_000,
            "the start anchor must survive every merge (the user entry's timestamp)"
        );
        assert_eq!(
            messages[0].duration_ms,
            Some(7_000),
            "duration_ms must equal the latest end timestamp minus the start \
             anchor (7s), not shrink when an out-of-order duplicate with an \
             earlier timestamp is merged"
        );
        assert_eq!(
            messages[0].tokens.output, 200,
            "token fields keep the per-field max across all duplicates"
        );
    }

    #[test]
    fn test_pending_request_start_is_cleared_between_assistant_messages() {
        // Regression: previously, the user-entry timestamp was set into
        // `pending_request_start_timestamp_ms` and never cleared after the
        // first assistant message consumed it. A subsequent assistant message
        // with no intervening user entry would then reuse the stale start
        // timestamp and report a wildly inflated duration.
        let content = r#"{"type":"user","timestamp":"2024-12-01T10:00:00.000Z","message":{"content":"Hello"}}
{"type":"assistant","timestamp":"2024-12-01T10:00:01.000Z","requestId":"req_001","message":{"id":"msg_001","model":"claude-3-5-sonnet","usage":{"input_tokens":100,"output_tokens":50}}}
{"type":"assistant","timestamp":"2024-12-01T10:01:30.000Z","requestId":"req_002","message":{"id":"msg_002","model":"claude-3-5-sonnet","usage":{"input_tokens":200,"output_tokens":80}}}"#;

        let file = create_test_file(content);
        let messages = parse_claude_file(file.path());

        assert_eq!(messages.len(), 2);
        assert_eq!(
            messages[0].duration_ms,
            Some(1_000),
            "first assistant should report duration vs the user entry (1s)"
        );
        assert_eq!(
            messages[1].duration_ms, None,
            "second assistant has no preceding user entry; duration must NOT \
             reuse the stale pending_request_start_timestamp_ms"
        );
    }

    #[test]
    fn test_entries_without_dedup_fields_still_processed() {
        let content = r#"{"type":"assistant","timestamp":"2024-12-01T10:00:00.000Z","message":{"model":"claude-3-5-sonnet","usage":{"input_tokens":100,"output_tokens":50}}}
{"type":"assistant","timestamp":"2024-12-01T10:00:01.000Z","message":{"model":"claude-3-5-sonnet","usage":{"input_tokens":200,"output_tokens":100}}}"#;

        let file = create_test_file(content);
        let messages = parse_claude_file(file.path());

        assert_eq!(
            messages.len(),
            2,
            "Entries without messageId/requestId should still be processed"
        );
    }

    #[test]
    fn test_user_messages_ignored() {
        let content = r#"{"type":"user","timestamp":"2024-12-01T10:00:00.000Z","message":{"content":"Hello"}}
{"type":"assistant","timestamp":"2024-12-01T10:00:01.000Z","requestId":"req_001","message":{"id":"msg_001","model":"claude-3-5-sonnet","usage":{"input_tokens":100,"output_tokens":50}}}"#;

        let file = create_test_file(content);
        let messages = parse_claude_file(file.path());

        assert_eq!(messages.len(), 1, "User messages should be ignored");
        assert_eq!(messages[0].tokens.input, 100);
    }

    #[test]
    fn test_turn_start_detection() {
        // Simulate: user asks → assistant responds → tool_result (as user) → assistant responds
        //         → real user asks again → assistant responds
        // Expected: 2 turns (tool_result should NOT count as a turn)
        let content = r#"{"type":"user","timestamp":"2024-12-01T10:00:00.000Z","message":{"content":"Hello"}}
{"type":"assistant","timestamp":"2024-12-01T10:00:01.000Z","requestId":"req_001","message":{"id":"msg_001","model":"claude-3-5-sonnet","usage":{"input_tokens":100,"output_tokens":50}}}
{"type":"user","timestamp":"2024-12-01T10:00:02.000Z","message":{"content":[{"type":"tool_result","tool_use_id":"tu_001","content":"file contents here"}]}}
{"type":"assistant","timestamp":"2024-12-01T10:00:03.000Z","requestId":"req_002","message":{"id":"msg_002","model":"claude-3-5-sonnet","usage":{"input_tokens":200,"output_tokens":80}}}
{"type":"user","timestamp":"2024-12-01T10:00:04.000Z","message":{"content":"Thanks, now do X"}}
{"type":"assistant","timestamp":"2024-12-01T10:00:05.000Z","requestId":"req_003","message":{"id":"msg_003","model":"claude-3-5-sonnet","usage":{"input_tokens":300,"output_tokens":120}}}"#;

        let file = create_test_file(content);
        let messages = parse_claude_file(file.path());

        assert_eq!(
            messages.len(),
            3,
            "Should include 3 assistant messages; tool_result without explicit tokens is not counted"
        );
        let assistant_messages: Vec<_> = messages
            .iter()
            .filter(|message| message.tokens.output > 0)
            .collect();
        assert_eq!(
            assistant_messages.len(),
            3,
            "Should have 3 assistant usage messages"
        );

        // First assistant after first human user → turn start
        assert!(
            assistant_messages[0].is_turn_start,
            "First response should be turn start"
        );
        // Assistant after tool_result → NOT a new turn
        assert!(
            !assistant_messages[1].is_turn_start,
            "Response after tool_result should NOT be turn start"
        );
        // First assistant after second human user → turn start
        assert!(
            assistant_messages[2].is_turn_start,
            "Response after real user input should be turn start"
        );

        let turn_count: usize = messages.iter().filter(|m| m.is_turn_start).count();
        assert_eq!(turn_count, 2, "Should detect 2 turns");
    }

    #[test]
    fn test_turn_start_ignores_system_messages() {
        // XML-tagged content like <local-command-stdout> should not count as turns
        let content = r#"{"type":"user","timestamp":"2024-12-01T10:00:00.000Z","message":{"content":"Do something"}}
{"type":"assistant","timestamp":"2024-12-01T10:00:01.000Z","requestId":"req_001","message":{"id":"msg_001","model":"claude-3-5-sonnet","usage":{"input_tokens":100,"output_tokens":50}}}
{"type":"user","timestamp":"2024-12-01T10:00:02.000Z","message":{"content":"<local-command-stdout>ok</local-command-stdout>"}}
{"type":"assistant","timestamp":"2024-12-01T10:00:03.000Z","requestId":"req_002","message":{"id":"msg_002","model":"claude-3-5-sonnet","usage":{"input_tokens":200,"output_tokens":80}}}"#;

        let file = create_test_file(content);
        let messages = parse_claude_file(file.path());

        assert_eq!(messages.len(), 2);
        assert!(
            messages[0].is_turn_start,
            "First response after human input is a turn"
        );
        assert!(
            !messages[1].is_turn_start,
            "Response after local-command should NOT be a turn"
        );

        let turn_count: usize = messages.iter().filter(|m| m.is_turn_start).count();
        assert_eq!(turn_count, 1);
    }

    #[test]
    fn test_turn_start_without_user_message() {
        // No user message → no turn starts (e.g. headless or partial log)
        let content = r#"{"type":"assistant","timestamp":"2024-12-01T10:00:00.000Z","message":{"model":"claude-3-5-sonnet","usage":{"input_tokens":100,"output_tokens":50}}}
{"type":"assistant","timestamp":"2024-12-01T10:00:01.000Z","message":{"model":"claude-3-5-sonnet","usage":{"input_tokens":200,"output_tokens":100}}}"#;

        let file = create_test_file(content);
        let messages = parse_claude_file(file.path());

        assert_eq!(messages.len(), 2);
        assert!(!messages[0].is_turn_start);
        assert!(!messages[1].is_turn_start);
    }

    #[test]
    fn test_token_breakdown_parsing() {
        let content = r#"{"type":"assistant","timestamp":"2024-12-01T10:00:00.000Z","requestId":"req_001","message":{"id":"msg_001","model":"claude-3-5-sonnet","usage":{"input_tokens":1000,"output_tokens":500,"cache_read_input_tokens":200,"cache_creation_input_tokens":100}}}"#;

        let file = create_test_file(content);
        let messages = parse_claude_file(file.path());

        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].tokens.input, 1000);
        assert_eq!(messages[0].tokens.output, 500);
        assert_eq!(messages[0].tokens.cache_read, 200);
        assert_eq!(messages[0].tokens.cache_write, 100);
        assert_eq!(messages[0].tokens.reasoning, 0);
    }

    #[test]
    fn test_opus_4_7_usage_is_parsed_when_usage_metadata_exists() {
        let content = r#"{"type":"assistant","timestamp":"2026-04-16T10:00:00.000Z","requestId":"req_opus47","message":{"id":"msg_opus47","model":"claude-opus-4-7","usage":{"input_tokens":321,"output_tokens":654,"cache_read_input_tokens":987,"cache_creation_input_tokens":111}}}"#;

        let file = create_test_file(content);
        let messages = parse_claude_file(file.path());

        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].model_id, "claude-opus-4-7");
        assert_eq!(messages[0].provider_id, "anthropic");
        assert_eq!(messages[0].tokens.input, 321);
        assert_eq!(messages[0].tokens.output, 654);
        assert_eq!(messages[0].tokens.cache_read, 987);
        assert_eq!(messages[0].tokens.cache_write, 111);
    }

    #[test]
    fn test_tool_result_without_explicit_tokens_is_not_char_estimated() {
        // tokscale#1011: Claude Code never writes token metadata on tool_result
        // blocks. The next assistant turn's API usage already includes that
        // content, so ceil(chars/4) would double-count.
        let content = r#"{"type":"user","timestamp":"2026-05-27T10:00:00.000Z","message":{"model":"anthropic/claude-4-6-sonnet","content":[{"type":"tool_result","tool_use_id":"toolu_input","tool_output":{"output":"abcdefghijklmnop"}}]}}"#;

        let file = create_test_file(content);
        let messages = parse_claude_file(file.path());

        assert!(
            messages.is_empty(),
            "tool_result rows without explicit token metadata must not be char-estimated"
        );
    }

    /// History retention across an in-place transcript rewrite is only sound
    /// for keys that identify a message by content across files. This pins
    /// which of the parser's own key shapes qualify, so a future key change
    /// trips here rather than silently making a retained copy double count.
    #[test]
    fn test_only_content_derived_dedup_keys_are_globally_stable() {
        let tool_result =
            tool_result_dedup_key("claude", "0f1e2d3c-session", "tool_result:toolu_1");
        assert!(
            !dedup_key_is_globally_stable(&tool_result),
            "tool-result keys embed the transcript file stem: {tool_result}"
        );

        // The two shapes `parse_claude_file` mints for assistant turns.
        assert!(dedup_key_is_globally_stable("msg_01ABC:req_01XYZ"));
        assert!(dedup_key_is_globally_stable("message:msg_01ABC"));
    }

    #[test]
    fn test_cc_mirror_tool_result_keeps_variant_client_and_provider() {
        let content = r#"{"type":"user","timestamp":"2026-05-27T10:00:00.000Z","message":{"model":"sonnet","content":[{"type":"tool_result","tool_use_id":"toolu_cc_mirror","tool_output":{"input_tokens":7,"output":"tool output"}}]}}"#;

        let (_temp_dir, path) = create_cc_mirror_project_file(
            content,
            "zai-worker",
            "zai",
            "project-one",
            "session.jsonl",
        );
        let messages = parse_claude_file(&path);

        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].client, "cc-mirror/zai-worker");
        assert_eq!(messages[0].provider_id, "zai");
        assert_eq!(messages[0].model_id, "sonnet");
        assert_eq!(messages[0].tokens.input, 7);
        assert_eq!(messages[0].message_count, 0);
        assert_eq!(
            messages[0].billing_identity,
            crate::sessions::BillingIdentity::Known {
                id: "zai".into(),
                origin: crate::sessions::BillingIdentityOrigin::ExplicitSession,
            }
        );
    }

    #[test]
    fn tool_result_duplicate_prefers_record_billing_in_both_orders() {
        let session = r#"{"type":"user","timestamp":"2026-05-27T10:00:00.000Z","message":{"model":"sonnet","content":[{"type":"tool_result","tool_use_id":"toolu_billing","tool_output":{"input_tokens":4}}]}}"#;
        let record = r#"{"type":"user","timestamp":"2026-05-27T10:00:00.100Z","message":{"model":"sonnet","providerId":"vertex","content":[{"type":"tool_result","tool_use_id":"toolu_billing","tool_output":{"input_tokens":8}}]}}"#;
        for content in [
            format!("{session}\n{record}"),
            format!("{record}\n{session}"),
        ] {
            let (_temp_dir, path) = create_cc_mirror_project_file(
                &content,
                "zai-worker",
                "zai",
                "project-one",
                "session.jsonl",
            );
            let messages = parse_claude_file(&path);
            assert_eq!(messages.len(), 1);
            assert_eq!(messages[0].tokens.input, 8);
            assert_eq!(
                messages[0].billing_identity,
                crate::sessions::BillingIdentity::Known {
                    id: "vertex".into(),
                    origin: crate::sessions::BillingIdentityOrigin::ExplicitRecord,
                }
            );
        }
    }

    #[test]
    fn test_tool_result_duplicate_uses_max_input_tokens() {
        let content = r#"{"type":"tool_result","timestamp":"2026-05-27T10:00:00.000Z","model":"anthropic/claude-4-6-sonnet","tool_result":{"tool_use_id":"toolu_stream","tool_output":{"output":"abcdefghijklmnop","input_tokens":4}}}
{"type":"tool_result","timestamp":"2026-05-27T10:00:00.100Z","model":"anthropic/claude-4-6-sonnet","tool_result":{"tool_use_id":"toolu_stream","tool_output":{"output":"abcdefghijklmnopqrstuvwxyzabcd","input_tokens":8}}}"#;

        let file = create_test_file(content);
        let messages = parse_claude_file(file.path());

        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].model_id, "claude-sonnet-4-6");
        assert_eq!(messages[0].tokens.input, 8);
        assert_eq!(messages[0].timestamp, 1_779_876_000_100);
    }

    #[test]
    fn test_tool_result_repeated_in_same_record_is_not_counted_twice() {
        let content = r#"{"type":"tool_result","timestamp":"2026-05-27T10:00:00.000Z","model":"anthropic/claude-4-6-sonnet","tool_result":{"tool_use_id":"toolu_same","tool_output":{"output":"abcdefghijklmnop","input_tokens":4}},"message":{"content":[{"type":"tool_result","tool_use_id":"toolu_same","tool_output":{"output":"abcdefghijklmnop","input_tokens":4}}]}}"#;

        let file = create_test_file(content);
        let messages = parse_claude_file(file.path());

        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].tokens.input, 4);
    }

    #[test]
    fn test_tool_result_prefers_input_token_metadata_over_char_estimate() {
        let content = r#"{"type":"user","timestamp":"2026-05-27T10:00:00.000Z","message":{"model":"claude-sonnet-4-6","content":[{"type":"tool_result","tool_use_id":"toolu_metadata","tool_output":{"output":"abcdefghijklmnopqrstuvwxyzabcd","input_tokens":3}}]}}"#;

        let file = create_test_file(content);
        let messages = parse_claude_file(file.path());

        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].tokens.input, 3);
    }

    #[test]
    fn test_synthetic_notice_does_not_seed_an_unmodelled_tool_result() {
        let content = r#"{"type":"user","timestamp":"2026-06-24T01:00:00.000Z","message":{"role":"user","content":[{"type":"text","text":"hi"}]}}
{"type":"assistant","timestamp":"2026-06-24T01:00:01.000Z","isApiErrorMessage":true,"error":"unknown","message":{"id":"m1","role":"assistant","model":"<synthetic>","usage":{"input_tokens":0,"output_tokens":0,"cache_creation_input_tokens":0,"cache_read_input_tokens":0},"content":[{"type":"text","text":"API Error"}]}}
{"type":"user","timestamp":"2026-06-24T01:00:02.000Z","message":{"role":"user","content":[{"tool_use_id":"toolu_1","type":"tool_result","content":"XXXXXXXXXXXXXXXX"}]}}"#;

        let file = create_test_file(content);
        let messages = parse_claude_file(file.path());

        assert!(messages.is_empty());
    }

    #[test]
    fn test_synthetic_notice_does_not_hide_an_explicitly_modelled_tool_result() {
        let content = r#"{"type":"assistant","timestamp":"2026-06-24T01:00:01.000Z","message":{"model":"<synthetic>","usage":{"input_tokens":0,"output_tokens":0}}}
{"type":"user","timestamp":"2026-06-24T01:00:02.000Z","message":{"model":"claude-sonnet-4-6","content":[{"tool_use_id":"toolu_1","type":"tool_result","tool_output":{"output":"XXXXXXXXXXXXXXXX","input_tokens":4}}]}}"#;

        let file = create_test_file(content);
        let messages = parse_claude_file(file.path());

        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].model_id, "claude-sonnet-4-6");
        // Explicit tool-result token metadata is honored even after a
        // synthetic notice; the char fallback stays off for this client (#1011).
        assert_eq!(messages[0].tokens.input, 4);
    }

    #[test]
    fn test_inherited_synthetic_model_does_not_price_a_tool_result() {
        // A `<synthetic>` notice that is not immediately followed by the tool
        // result in the same transcript still leaves the placeholder as the
        // inherited carrier model. The usage must be dropped rather than
        // emitted as `unknown/<synthetic>`: submission cannot price that model,
        // so it either excludes the row or fails outright depending on pricing
        // coverage. See the guard in `extract_claude_tool_result_message`.
        let context = ClaudeToolResultContext {
            entry: &ClaudeEntry {
                entry_type: "user".to_string(),
                timestamp: Some("2026-05-30T01:00:00.000Z".to_string()),
                message: None,
                request_id: None,
                is_sidechain: false,
                agent_id: None,
                session_id: None,
                provider_id: None,
                uuid: None,
                entrypoint: None,
            },
            last_model: Some("<synthetic>"),
            last_provider_hint: None,
            client_id: "claude",
            default_provider_hint: None,
            session_id: "session",
            fallback_timestamp: 1_782_259_200_000,
            workspace_key: None,
            workspace_label: None,
            sidechain_agent: None,
            suppress_unattributed: false,
            allow_char_estimate: true,
        };
        let raw = r#"{"type":"user","timestamp":"2026-05-30T01:00:00.000Z","message":{"role":"user","content":[{"tool_use_id":"toolu_1","type":"tool_result","content":"XXXXXXXXXXXXXXXX"}]}}"#;

        assert!(extract_claude_tool_result_message(raw, context).is_none());
    }

    #[test]
    fn test_synthetic_notice_does_not_emit_a_provider_only_tool_result() {
        let content = r#"{"type":"assistant","timestamp":"2026-06-24T01:00:01.000Z","message":{"model":"<synthetic>","usage":{"input_tokens":0,"output_tokens":0}}}
{"type":"user","timestamp":"2026-06-24T01:00:02.000Z","provider":"openrouter","message":{"content":[{"tool_use_id":"toolu_1","type":"tool_result","content":"XXXXXXXXXXXXXXXX"}]}}"#;

        let file = create_test_file(content);
        let messages = parse_claude_file(file.path());

        assert!(messages.is_empty());
    }

    #[test]
    fn test_api_reported_input_not_inflated_by_tool_result_char_estimate() {
        // Minimal repro from tokscale#1011: assistant usage.input_tokens=7 plus a
        // 21-char tool_result. Before the fix, reported input was 13
        // (7 + ceil(21/4)=6). After, only the API figure remains.
        let content = concat!(
            r#"{"type":"assistant","timestamp":"2026-05-27T10:00:00.000Z","message":{"id":"msg_api","model":"claude-sonnet-4-6","content":[{"type":"tool_use","id":"toolu_1","name":"Read","input":{"path":"/tmp/x"}}],"usage":{"input_tokens":7,"output_tokens":1}}}"#,
            "\n",
            r#"{"type":"user","timestamp":"2026-05-27T10:00:01.000Z","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_1","content":"123456789012345678901"}]}}"#,
            "\n",
        );
        let file = create_test_file(content);
        let messages = parse_claude_file(file.path());

        let total_input: i64 = messages.iter().map(|m| m.tokens.input).sum();
        assert_eq!(
            total_input, 7,
            "tool_result char estimate must not stack on API input_tokens; got {messages:#?}"
        );
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].tokens.output, 1);
    }

    #[test]
    fn test_assistant_usage_with_tool_use_is_not_estimated_from_prompt_text() {
        let content = r#"{"type":"assistant","timestamp":"2026-05-27T10:00:00.000Z","message":{"id":"msg_tool_use","model":"claude-sonnet-4-6","content":[{"type":"tool_use","id":"toolu_1","name":"Read","input":{"file_path":"/tmp/large.txt"}}],"usage":{"input_tokens":100,"output_tokens":50}}}"#;

        let file = create_test_file(content);
        let messages = parse_claude_file(file.path());

        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].tokens.input, 100);
        assert_eq!(messages[0].tokens.output, 50);
    }

    #[test]
    fn test_anthropic_prefixed_claude_model_is_canonicalized() {
        let content = r#"{"type":"assistant","timestamp":"2026-05-27T10:00:00.000Z","message":{"model":"anthropic/claude-4-6-sonnet","usage":{"input_tokens":100,"output_tokens":50}}}"#;

        let file = create_test_file(content);
        let messages = parse_claude_file(file.path());

        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].model_id, "claude-sonnet-4-6");
        assert_eq!(messages[0].provider_id, "anthropic");
    }

    #[test]
    fn test_multi_provider_models_infer_provider_from_model() {
        let content = r#"{"type":"assistant","timestamp":"2026-02-18T10:00:00.000Z","message":{"model":"claude-opus-4-6","usage":{"input_tokens":100,"output_tokens":10}}}
{"type":"assistant","timestamp":"2026-02-18T10:00:01.000Z","message":{"model":"gpt-5.3-codex","usage":{"input_tokens":200,"output_tokens":20}}}
{"type":"assistant","timestamp":"2026-02-18T10:00:02.000Z","message":{"model":"gemini-3-flash-preview","usage":{"input_tokens":300,"output_tokens":30}}}
{"type":"assistant","timestamp":"2026-02-18T10:00:03.000Z","message":{"model":"MiniMax-M2.1","usage":{"input_tokens":400,"output_tokens":40}}}
{"type":"assistant","timestamp":"2026-02-18T10:00:04.000Z","message":{"model":"<synthetic>","usage":{"input_tokens":500,"output_tokens":50}}}"#;

        let file = create_test_file(content);
        let messages = parse_claude_file(file.path());

        assert_eq!(messages.len(), 4);
        assert_eq!(messages[0].provider_id, "anthropic");
        assert_eq!(messages[1].provider_id, "openai");
        assert_eq!(messages[2].provider_id, "google");
        assert_eq!(messages[3].provider_id, "minimax");
        assert!(!messages
            .iter()
            .any(|message| message.model_id == "<synthetic>"));
    }

    #[test]
    fn test_multi_provider_models_prefer_specific_model_over_default_anthropic_hint() {
        let content = r#"{"type":"assistant","provider":"anthropic","timestamp":"2026-02-18T10:00:00.000Z","message":{"model":"gpt-5.3-codex","usage":{"input_tokens":200,"output_tokens":20}}}"#;

        let file = create_test_file(content);
        let messages = parse_claude_file(file.path());

        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].model_id, "gpt-5.3-codex");
        assert_eq!(messages[0].provider_id, "openai");
    }

    #[test]
    fn test_nodecode_model_infers_nodecode_provider_over_default_anthropic_hint() {
        let content = r#"{"type":"assistant","timestamp":"2026-12-10T09:00:00.000Z","message":{"model":"nodecode-cyber-v1","usage":{"input_tokens":100,"output_tokens":10}}}
{"type":"assistant","provider":"anthropic","timestamp":"2026-12-10T09:00:01.000Z","message":{"model":"nodecode-cyber-v1","usage":{"input_tokens":200,"output_tokens":20}}}"#;

        let file = create_test_file(content);
        let messages = parse_claude_file(file.path());

        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0].model_id, "nodecode-cyber-v1");
        assert_eq!(messages[0].provider_id, "nodecode");
        assert_eq!(messages[1].model_id, "nodecode-cyber-v1");
        assert_eq!(messages[1].provider_id, "nodecode");
    }

    #[test]
    fn test_multi_provider_models_preserve_reseller_provider_hint() {
        let content = r#"{"type":"assistant","timestamp":"2026-02-18T10:00:00.000Z","message":{"provider":"openrouter/anthropic","model":"claude-opus-4-6","usage":{"input_tokens":100,"output_tokens":10}}}"#;

        let file = create_test_file(content);
        let messages = parse_claude_file(file.path());

        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].model_id, "claude-opus-4-6");
        assert_eq!(messages[0].provider_id, "openrouter");
    }

    #[test]
    fn test_headless_json_output() {
        let content = r#"{"type":"message","message":{"model":"claude-3-5-sonnet","usage":{"input_tokens":120,"output_tokens":60,"cache_read_input_tokens":10}}}"#;
        let file = tempfile::Builder::new().suffix(".json").tempfile().unwrap();
        std::fs::write(file.path(), content).unwrap();

        let messages = parse_claude_file(file.path());

        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].model_id, "claude-3-5-sonnet");
        assert_eq!(messages[0].tokens.input, 120);
        assert_eq!(messages[0].tokens.output, 60);
        assert_eq!(messages[0].tokens.cache_read, 10);
    }

    #[test]
    fn test_headless_json_output_infers_subprovider() {
        let content = r#"{"type":"message","message":{"model":"gpt-5.3-codex","usage":{"input_tokens":120,"output_tokens":60,"cache_read_input_tokens":10}}}"#;
        let file = tempfile::Builder::new().suffix(".json").tempfile().unwrap();
        std::fs::write(file.path(), content).unwrap();

        let messages = parse_claude_file(file.path());

        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].model_id, "gpt-5.3-codex");
        assert_eq!(messages[0].provider_id, "openai");
    }

    #[test]
    fn test_headless_json_output_keeps_workspace_metadata() {
        let content = r#"{"type":"message","message":{"model":"claude-3-5-sonnet","usage":{"input_tokens":120,"output_tokens":60,"cache_read_input_tokens":10}}}"#;
        let (_dir, path) = create_project_file(content, "myproject", "session.json");

        let messages = parse_claude_file(&path);

        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].workspace_key.as_deref(), Some("myproject"));
        assert_eq!(messages[0].workspace_label.as_deref(), Some("myproject"));
    }

    #[test]
    fn test_headless_stream_output() {
        let content = r#"{"type":"message_start","timestamp":"2025-01-01T00:00:00Z","message":{"id":"msg_1","model":"claude-3-5-sonnet","usage":{"input_tokens":200,"cache_read_input_tokens":20,"cache_creation_input_tokens":5}}}
{"type":"message_delta","usage":{"output_tokens":80}}
{"type":"message_stop"}"#;
        let file = create_test_file(content);
        let messages = parse_claude_file(file.path());

        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].model_id, "claude-3-5-sonnet");
        assert_eq!(messages[0].tokens.input, 200);
        assert_eq!(messages[0].tokens.output, 80);
        assert_eq!(messages[0].tokens.cache_read, 20);
        assert_eq!(messages[0].tokens.cache_write, 5);
    }

    #[test]
    fn test_headless_stream_cache_write_1h_survives_a_later_event_without_it() {
        let content = r#"{"type":"message_start","timestamp":"2025-01-01T00:00:00Z","message":{"id":"msg_1","model":"claude-3-5-sonnet","usage":{"input_tokens":200,"cache_creation":{"ephemeral_1h_input_tokens":100}}}}
{"type":"message_delta","usage":{"output_tokens":80,"cache_creation_input_tokens":100}}
{"type":"message_stop"}"#;
        let file = create_test_file(content);
        let messages = parse_claude_file(file.path());

        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].tokens.cache_write, 100);
        assert_eq!(messages[0].tokens.cache_write_1h, 100);
    }

    #[test]
    fn test_headless_stream_output_infers_subprovider() {
        let content = r#"{"type":"message_start","timestamp":"2026-02-18T10:00:00Z","message":{"id":"msg_1","model":"gemini-3-pro-preview","usage":{"input_tokens":200,"cache_read_input_tokens":20}}}
{"type":"message_delta","usage":{"output_tokens":80}}
{"type":"message_stop"}"#;
        let file = create_test_file(content);
        let messages = parse_claude_file(file.path());

        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].model_id, "gemini-3-pro-preview");
        assert_eq!(messages[0].provider_id, "google");
        assert_eq!(messages[0].tokens.input, 200);
        assert_eq!(messages[0].tokens.output, 80);
    }

    #[test]
    fn test_headless_synthetic_stream_deltas_do_not_leak_into_next_response() {
        let content = r#"{"type":"message_start","timestamp":"2026-06-24T01:00:00Z","message":{"model":"<synthetic>","usage":{"input_tokens":0}}}
{"type":"message_delta","usage":{"output_tokens":999,"cache_read_input_tokens":888}}
{"type":"message_stop"}
{"type":"message_start","timestamp":"2026-06-24T01:00:02Z","message":{"model":"claude-sonnet-4-6","usage":{"input_tokens":10,"cache_read_input_tokens":2}}}
{"type":"message_delta","usage":{"output_tokens":3}}
{"type":"message_stop"}"#;
        let file = create_test_file(content);
        let messages = parse_claude_file(file.path());

        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].model_id, "claude-sonnet-4-6");
        assert_eq!(messages[0].tokens.input, 10);
        assert_eq!(messages[0].tokens.output, 3);
        assert_eq!(messages[0].tokens.cache_read, 2);
    }

    #[test]
    fn test_truncated_headless_synthetic_stream_does_not_leak_into_next_response() {
        let content = r#"{"type":"message_start","timestamp":"2026-06-24T01:00:00Z","message":{"model":"<synthetic>","usage":{"input_tokens":0}}}
{"type":"message_delta","usage":{"output_tokens":999,"cache_read_input_tokens":888}}
{"type":"message_start","timestamp":"2026-06-24T01:00:02Z","message":{"model":"claude-sonnet-4-6","usage":{"input_tokens":10,"cache_read_input_tokens":2}}}
{"type":"message_delta","usage":{"output_tokens":3}}
{"type":"message_stop"}"#;
        let file = create_test_file(content);
        let messages = parse_claude_file(file.path());

        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].model_id, "claude-sonnet-4-6");
        assert_eq!(messages[0].tokens.input, 10);
        assert_eq!(messages[0].tokens.output, 3);
        assert_eq!(messages[0].tokens.cache_read, 2);
    }

    #[test]
    fn test_workspace_metadata_from_claude_project_path() {
        let content = r#"{"type":"assistant","timestamp":"2024-12-01T10:00:00.000Z","message":{"model":"claude-3-5-sonnet","usage":{"input_tokens":100,"output_tokens":50}}}"#;
        let (_dir, path) = create_project_file(content, "myproject", "session.jsonl");

        let messages = parse_claude_file(&path);

        assert_eq!(messages.len(), 1);
        assert_eq!(
            messages[0].workspace_key,
            Some(crate::sessions::SharedStr::from("myproject"))
        );
        assert_eq!(
            messages[0].workspace_label,
            Some(crate::sessions::SharedStr::from("myproject"))
        );
    }

    #[test]
    fn test_wrapper_transcript_with_usage_is_parsed() {
        let content = r#"{"type":"user","timestamp":"2026-04-01T10:00:00.000Z","message":{"content":"Wrapped prompt"}}
{"type":"assistant","timestamp":"2026-04-01T10:00:01.000Z","requestId":"req_wrapper","message":{"id":"msg_wrapper","model":"claude-sonnet-4","usage":{"input_tokens":123,"output_tokens":45,"cache_read_input_tokens":67,"cache_creation_input_tokens":8}}}"#;
        let (_dir, path) = create_transcript_file(content, "ses_123456789012345678901234567.jsonl");

        let messages = parse_claude_file(&path);

        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].session_id, "ses_123456789012345678901234567");
        assert_eq!(messages[0].model_id, "claude-sonnet-4");
        assert_eq!(messages[0].tokens.input, 123);
        assert_eq!(messages[0].tokens.output, 45);
        assert_eq!(messages[0].tokens.cache_read, 67);
        assert_eq!(messages[0].tokens.cache_write, 8);
        assert_eq!(messages[0].workspace_key, None);
        assert_eq!(messages[0].workspace_label, None);
    }

    #[test]
    fn test_wrapper_transcript_without_usage_is_skipped() {
        let content = r#"{"type":"user","timestamp":"2026-04-01T10:00:00.000Z","message":{"content":"Wrapped prompt"}}
{"type":"tool_use","timestamp":"2026-04-01T10:00:01.000Z","message":{"content":"Run tool"}}
{"type":"tool_result","timestamp":"2026-04-01T10:00:02.000Z","message":{"content":"Tool result"}}"#;
        let (_dir, path) = create_transcript_file(content, "ses_765432109876543210987654321.jsonl");

        let messages = parse_claude_file(&path);

        assert!(
            messages.is_empty(),
            "wrapper transcripts without usage metadata must not be estimated"
        );
    }

    #[test]
    fn test_bare_transcript_with_tool_outputs_is_not_estimated() {
        let content = r#"{"type":"tool_use","timestamp":"2026-04-01T10:00:00.000Z","tool_name":"read","tool_input":{"filePath":"/src/main.rs"}}
{"type":"tool_result","timestamp":"2026-04-01T10:00:01.000Z","tool_name":"read","tool_input":{"filePath":"/src/main.rs"},"tool_output":{"output":"fn main() {\n    println!(\"Hello, world!\");\n}\n"}}
{"type":"tool_use","timestamp":"2026-04-01T10:00:02.000Z","tool_name":"bash","tool_input":{"command":"cargo build"}}
{"type":"tool_result","timestamp":"2026-04-01T10:00:03.000Z","tool_name":"bash","tool_input":{"command":"cargo build"},"tool_output":{"output":"   Compiling myproject v0.1.0\n    Finished dev [unoptimized + debuginfo] target(s) in 2.34s\n"}}"#;
        let (_dir, path) = create_transcript_file(content, "ses_aabbccdd11223344556677889.jsonl");

        let messages = parse_claude_file(&path);

        assert!(
            messages.is_empty(),
            "bare transcripts with only tool outputs must not produce estimated token messages"
        );
    }

    #[test]
    fn test_project_transcript_with_tool_outputs_is_not_char_estimated() {
        // Same rule as bare transcripts (tokscale#1011): project sessions'
        // assistant usage already includes tool_result text.
        let content = r#"{"type":"tool_result","timestamp":"2026-04-01T10:00:01.000Z","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_001","content":[{"type":"text","text":"fn main() { println!(\"hello\"); }"}]}]}}"#;
        let temp_dir = tempfile::tempdir().unwrap();
        let path = temp_dir
            .path()
            .join(".claude")
            .join("projects")
            .join("myproject")
            .join("ses_project123.jsonl");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, content).unwrap();

        let messages = parse_claude_file(&path);

        assert!(
            messages.is_empty(),
            "project transcripts must not char-estimate tool_result rows without explicit tokens"
        );
    }

    #[test]
    fn test_bare_transcript_with_explicit_tool_result_tokens_is_counted() {
        // Bare transcripts must not char-estimate tokens, but explicit tool-result
        // token counts (e.g. reported by the originating client) should still be honored.
        let content = r#"{"type":"tool_result","timestamp":"2026-04-01T10:00:01.000Z","tool_name":"read","input_tokens":42,"tool_output":{"output":"fn main() {\n    println!(\"Hello, world!\");\n}\n"}}"#;
        let (_dir, path) = create_transcript_file(content, "ses_explicit112233445566778899.jsonl");

        let messages = parse_claude_file(&path);

        assert_eq!(
            messages.len(),
            1,
            "bare transcripts must still count explicit tool-result token usage"
        );
        assert_eq!(messages[0].tokens.input, 42);
    }

    #[test]
    fn test_transcripts_dir_under_project_keeps_workspace_attribution() {
        // A `transcripts/` directory nested under a resolvable `projects/<key>/`
        // path must still resolve workspace attribution. Char estimation is off
        // everywhere now (#1011), so pin the workspace via an assistant usage row.
        let content = r#"{"type":"assistant","timestamp":"2026-04-01T10:00:01.000Z","message":{"model":"claude-sonnet-4-6","usage":{"input_tokens":10,"output_tokens":2}}}"#;
        let temp_dir = tempfile::tempdir().unwrap();
        let path = temp_dir
            .path()
            .join("projects")
            .join("myproject")
            .join("transcripts")
            .join("ses_scoped112233445566778899.jsonl");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, content).unwrap();

        let messages = parse_claude_file(&path);

        assert_eq!(messages.len(), 1);
        assert_eq!(
            messages[0].workspace_key,
            Some(crate::sessions::SharedStr::from("myproject"))
        );
        assert_eq!(messages[0].tokens.input, 10);
    }

    // --- Sidechain / Agent tracking tests ---

    /// Helper: create a sidechain JSONL file and optional meta sidecar in a nested layout.
    fn create_sidechain_files(
        project: &str,
        parent_session: &str,
        agent_file_stem: &str,
        jsonl_content: &str,
        meta_content: Option<&str>,
    ) -> (TempDir, std::path::PathBuf) {
        let temp_dir = tempfile::tempdir().unwrap();
        let subagents_dir = temp_dir
            .path()
            .join(".claude")
            .join("projects")
            .join(project)
            .join(parent_session)
            .join("subagents");
        std::fs::create_dir_all(&subagents_dir).unwrap();

        let jsonl_path = subagents_dir.join(format!("{}.jsonl", agent_file_stem));
        std::fs::write(&jsonl_path, jsonl_content).unwrap();

        if let Some(meta) = meta_content {
            let meta_path = subagents_dir.join(format!("{}.meta.json", agent_file_stem));
            std::fs::write(&meta_path, meta).unwrap();
        }

        (temp_dir, jsonl_path)
    }

    #[test]
    fn test_sidechain_nested_with_meta_sidecar() {
        let jsonl = r#"{"type":"user","isSidechain":true,"sessionId":"parent-uuid-001","agentId":"abc123","timestamp":"2024-12-01T10:00:00.000Z","message":{"content":"Find files"}}
{"type":"assistant","isSidechain":true,"sessionId":"parent-uuid-001","agentId":"abc123","timestamp":"2024-12-01T10:00:01.000Z","requestId":"req_s01","message":{"id":"msg_s01","model":"claude-3-5-sonnet","usage":{"input_tokens":200,"output_tokens":80,"cache_read_input_tokens":50}}}"#;
        let meta = r#"{"agentType":"explore","description":"Find session creation UI"}"#;

        let (_dir, path) = create_sidechain_files(
            "myproject",
            "parent-uuid-001",
            "agent-abc123",
            jsonl,
            Some(meta),
        );
        let messages = parse_claude_file(&path);

        assert_eq!(messages.len(), 1);
        assert_eq!(
            messages[0].agent,
            Some(crate::sessions::SharedStr::from("Explore")),
            "Should resolve agent name from meta sidecar and normalize"
        );
        assert_eq!(
            messages[0].session_id, "parent-uuid-001",
            "Should use parent session ID from transcript, not filename"
        );
        assert_eq!(messages[0].tokens.input, 200);
        assert_eq!(messages[0].tokens.output, 80);
        assert_eq!(messages[0].tokens.cache_read, 50);
    }

    #[test]
    fn test_sidechain_nested_without_meta_falls_back() {
        let jsonl = r#"{"type":"user","isSidechain":true,"sessionId":"parent-uuid-002","agentId":"def456","timestamp":"2024-12-01T10:00:00.000Z","message":{"content":"Do something"}}
{"type":"assistant","isSidechain":true,"sessionId":"parent-uuid-002","agentId":"def456","timestamp":"2024-12-01T10:00:01.000Z","requestId":"req_s02","message":{"id":"msg_s02","model":"claude-3-5-sonnet","usage":{"input_tokens":100,"output_tokens":40}}}"#;

        let (_dir, path) =
            create_sidechain_files("myproject", "parent-uuid-002", "agent-def456", jsonl, None);
        let messages = parse_claude_file(&path);

        assert_eq!(messages.len(), 1);
        assert_eq!(
            messages[0].agent,
            Some(crate::sessions::SharedStr::from("Claude Code Subagent")),
            "Without meta sidecar, should fall back to generic label"
        );
        assert_eq!(messages[0].session_id, "parent-uuid-002");
    }

    /// Helper: create a deep nested-layout workflow transcript
    /// `.../projects/<project>/<parent_session>/subagents/workflows/<wf>/<agent_stem>.jsonl`.
    fn create_workflow_files(
        project: &str,
        parent_session: &str,
        workflow: &str,
        file_stem: &str,
        jsonl_content: &str,
        meta_content: Option<&str>,
    ) -> (TempDir, std::path::PathBuf) {
        let temp_dir = tempfile::tempdir().unwrap();
        let workflow_dir = temp_dir
            .path()
            .join(".claude")
            .join("projects")
            .join(project)
            .join(parent_session)
            .join("subagents")
            .join("workflows")
            .join(workflow);
        std::fs::create_dir_all(&workflow_dir).unwrap();

        let jsonl_path = workflow_dir.join(format!("{}.jsonl", file_stem));
        std::fs::write(&jsonl_path, jsonl_content).unwrap();

        if let Some(meta) = meta_content {
            let meta_path = workflow_dir.join(format!("{}.meta.json", file_stem));
            std::fs::write(&meta_path, meta).unwrap();
        }

        (temp_dir, jsonl_path)
    }

    #[test]
    fn test_workflow_agent_transcript_counts_tokens() {
        // #815: agent-*.jsonl nested under subagents/workflows/<wf>/ is a real
        // transcript and its usage must be counted, keyed to the parent session.
        let jsonl = r#"{"type":"user","isSidechain":true,"sessionId":"wf-parent-001","agentId":"wfa1","timestamp":"2024-12-01T10:00:00.000Z","message":{"content":"do work"}}
{"type":"assistant","isSidechain":true,"sessionId":"wf-parent-001","agentId":"wfa1","timestamp":"2024-12-01T10:00:01.000Z","requestId":"req_wf1","message":{"id":"msg_wf1","model":"claude-3-5-sonnet","usage":{"input_tokens":500,"output_tokens":200,"cache_read_input_tokens":100,"cache_creation_input_tokens":40}}}"#;
        let meta = r#"{"agentType":"workflow-subagent","spawnDepth":1}"#;

        let (_dir, path) = create_workflow_files(
            "myproject",
            "wf-parent-001",
            "wf_de048031",
            "agent-wfa1",
            jsonl,
            Some(meta),
        );
        let messages = parse_claude_file(&path);

        assert_eq!(messages.len(), 1);
        assert_eq!(
            messages[0].session_id, "wf-parent-001",
            "deep nested transcript must key to the parent session, not the file/workflow"
        );
        assert_eq!(messages[0].tokens.input, 500);
        assert_eq!(messages[0].tokens.output, 200);
        assert_eq!(messages[0].tokens.cache_read, 100);
        assert_eq!(messages[0].tokens.cache_write, 40);
        assert_eq!(
            messages[0].agent,
            Some(crate::sessions::SharedStr::from("Workflow Subagent")),
            "Tier 1 meta sidecar next to the deep nested transcript should resolve the name"
        );
    }

    #[test]
    fn test_workflow_journal_not_ingested() {
        // #815 CRITICAL: journal.jsonl is workflow orchestration metadata, not a
        // transcript. Even if it grows lines that superficially resemble usage, the
        // parser must drop the whole file.
        let journal = r#"{"type":"started","key":"v2:abc","agentId":"wfa1"}
{"type":"result","key":"v2:abc","agentId":"wfa1","result":{"verdict":"needs_fixes","summary":"Input tokens are estimated"}}
{"type":"assistant","isSidechain":true,"sessionId":"wf-parent-002","timestamp":"2024-12-01T10:00:01.000Z","requestId":"req_j","message":{"id":"msg_j","model":"claude-3-5-sonnet","usage":{"input_tokens":9999,"output_tokens":9999}}}"#;

        let (_dir, path) = create_workflow_files(
            "myproject",
            "wf-parent-002",
            "wf_journal",
            "journal",
            journal,
            None,
        );
        assert_eq!(path.file_name().unwrap().to_str().unwrap(), "journal.jsonl");
        let messages = parse_claude_file(&path);

        assert!(
            messages.is_empty(),
            "journal.jsonl must never be ingested, even with usage-shaped lines; got {:?}",
            messages
        );
    }

    #[test]
    fn test_tier2_deep_nested_workflow_recovers_agent() {
        // Deep nested layout without a meta sidecar: agent name must be recovered
        // from the parent session tool_use, proving find_parent_session_path walks
        // up past the extra workflows/<wf>/ levels.
        let temp_dir = tempfile::tempdir().unwrap();
        let project_dir = temp_dir
            .path()
            .join(".claude")
            .join("projects")
            .join("myproject");
        std::fs::create_dir_all(&project_dir).unwrap();

        let parent_session_id = "deep-parent-uuid";
        let parent_content = r#"{"type":"assistant","timestamp":"2024-12-01T10:00:00.000Z","message":{"id":"msg_dp","model":"claude-3-5-sonnet","role":"assistant","content":[{"type":"tool_use","id":"toolu_deep","name":"Agent","input":{"subagent_type":"code-reviewer","prompt":"review"}}],"usage":{"input_tokens":80,"output_tokens":40}}}
{"type":"user","timestamp":"2024-12-01T10:00:01.000Z","message":{"role":"user","content":[{"tool_use_id":"toolu_deep","type":"tool_result","content":[{"type":"text","text":"agentId: deepagent1 (use SendMessage)"}]}]}}"#;
        std::fs::write(
            project_dir.join(format!("{}.jsonl", parent_session_id)),
            parent_content,
        )
        .unwrap();

        let workflow_dir = project_dir
            .join(parent_session_id)
            .join("subagents")
            .join("workflows")
            .join("wf_deep");
        std::fs::create_dir_all(&workflow_dir).unwrap();
        let sidechain_content = r#"{"type":"user","isSidechain":true,"sessionId":"deep-parent-uuid","agentId":"deepagent1","timestamp":"2024-12-01T10:00:00.500Z","message":{"content":"task"}}
{"type":"assistant","isSidechain":true,"sessionId":"deep-parent-uuid","agentId":"deepagent1","timestamp":"2024-12-01T10:00:01.000Z","requestId":"req_deep","message":{"id":"msg_deep","model":"claude-3-5-sonnet","usage":{"input_tokens":300,"output_tokens":120}}}"#;
        let sidechain_path = workflow_dir.join("agent-deepagent1.jsonl");
        std::fs::write(&sidechain_path, sidechain_content).unwrap();

        let messages = parse_claude_file(&sidechain_path);

        assert_eq!(messages.len(), 1);
        assert_eq!(
            messages[0].agent,
            Some(crate::sessions::SharedStr::from("Code Reviewer")),
            "Tier 2 must resolve the agent name across the deep workflows/<wf>/ nesting"
        );
        assert_eq!(messages[0].session_id, parent_session_id);
        assert_eq!(messages[0].tokens.input, 300);
    }

    #[test]
    fn test_sidechain_flat_legacy_layout() {
        // Flat layout: agent file lives directly under the project dir, no meta sidecar
        let jsonl = r#"{"type":"user","isSidechain":true,"sessionId":"legacy-session-001","agentId":"ac0c74c","timestamp":"2024-12-01T10:00:00.000Z","message":{"content":"Warmup"}}
{"type":"assistant","isSidechain":true,"sessionId":"legacy-session-001","agentId":"ac0c74c","timestamp":"2024-12-01T10:00:01.000Z","requestId":"req_l01","message":{"id":"msg_l01","model":"claude-3-5-sonnet","usage":{"input_tokens":150,"output_tokens":60}}}"#;

        let (_dir, path) = create_project_file(jsonl, "myproject", "agent-ac0c74c.jsonl");
        let messages = parse_claude_file(&path);

        assert_eq!(messages.len(), 1);
        assert_eq!(
            messages[0].agent,
            Some(crate::sessions::SharedStr::from("Claude Code Subagent")),
            "Legacy flat layout has no meta → Tier 3 fallback"
        );
        assert_eq!(
            messages[0].session_id, "legacy-session-001",
            "Should use parent session ID from transcript body"
        );
    }

    #[test]
    fn test_sidechain_session_id_correction() {
        // Multiple sidechain files from the same parent should share the parent's session_id
        let make_jsonl = |agent_id: &str, req: &str, msg: &str| {
            format!(
                r#"{{"type":"user","isSidechain":true,"sessionId":"shared-parent-uuid","agentId":"{agent_id}","timestamp":"2024-12-01T10:00:00.000Z","message":{{"content":"task"}}}}
{{"type":"assistant","isSidechain":true,"sessionId":"shared-parent-uuid","agentId":"{agent_id}","timestamp":"2024-12-01T10:00:01.000Z","requestId":"{req}","message":{{"id":"{msg}","model":"claude-3-5-sonnet","usage":{{"input_tokens":100,"output_tokens":50}}}}}}"#
            )
        };

        let (_dir1, path1) = create_sidechain_files(
            "myproject",
            "shared-parent-uuid",
            "agent-aaa",
            &make_jsonl("aaa", "req_a", "msg_a"),
            Some(r#"{"agentType":"explore"}"#),
        );
        let (_dir2, path2) = create_sidechain_files(
            "myproject",
            "shared-parent-uuid",
            "agent-bbb",
            &make_jsonl("bbb", "req_b", "msg_b"),
            Some(r#"{"agentType":"executor"}"#),
        );
        let (_dir3, path3) = create_sidechain_files(
            "myproject",
            "shared-parent-uuid",
            "agent-ccc",
            &make_jsonl("ccc", "req_c", "msg_c"),
            None,
        );

        let msgs1 = parse_claude_file(&path1);
        let msgs2 = parse_claude_file(&path2);
        let msgs3 = parse_claude_file(&path3);

        // All three should share the parent session ID
        assert_eq!(msgs1[0].session_id, "shared-parent-uuid");
        assert_eq!(msgs2[0].session_id, "shared-parent-uuid");
        assert_eq!(msgs3[0].session_id, "shared-parent-uuid");

        // Agent names should differ
        assert_eq!(
            msgs1[0].agent,
            Some(crate::sessions::SharedStr::from("Explore"))
        );
        assert_eq!(
            msgs2[0].agent,
            Some(crate::sessions::SharedStr::from("Executor"))
        );
        assert_eq!(
            msgs3[0].agent,
            Some(crate::sessions::SharedStr::from("Claude Code Subagent"))
        );
    }

    #[test]
    fn test_sidechain_token_totals_preserved() {
        // Verify that sidechain parsing doesn't change token accounting
        let sidechain_jsonl = r#"{"type":"user","isSidechain":true,"sessionId":"parent-001","agentId":"xyz","timestamp":"2024-12-01T10:00:00.000Z","message":{"content":"task"}}
{"type":"assistant","isSidechain":true,"sessionId":"parent-001","agentId":"xyz","timestamp":"2024-12-01T10:00:01.000Z","requestId":"req_t1","message":{"id":"msg_t1","model":"claude-3-5-sonnet","usage":{"input_tokens":1000,"output_tokens":500,"cache_read_input_tokens":200,"cache_creation_input_tokens":100}}}
{"type":"assistant","isSidechain":true,"sessionId":"parent-001","agentId":"xyz","timestamp":"2024-12-01T10:00:02.000Z","requestId":"req_t2","message":{"id":"msg_t2","model":"claude-3-5-sonnet","usage":{"input_tokens":800,"output_tokens":300,"cache_read_input_tokens":150,"cache_creation_input_tokens":50}}}"#;

        let (_dir, path) = create_sidechain_files(
            "myproject",
            "parent-001",
            "agent-xyz",
            sidechain_jsonl,
            Some(r#"{"agentType":"code-reviewer"}"#),
        );
        let messages = parse_claude_file(&path);

        assert_eq!(messages.len(), 2);

        let total_input: i64 = messages.iter().map(|m| m.tokens.input).sum();
        let total_output: i64 = messages.iter().map(|m| m.tokens.output).sum();
        let total_cache_read: i64 = messages.iter().map(|m| m.tokens.cache_read).sum();
        let total_cache_write: i64 = messages.iter().map(|m| m.tokens.cache_write).sum();

        assert_eq!(total_input, 1800, "input: 1000 + 800");
        assert_eq!(total_output, 800, "output: 500 + 300");
        assert_eq!(total_cache_read, 350, "cache_read: 200 + 150");
        assert_eq!(total_cache_write, 150, "cache_write: 100 + 50");

        // Both messages should have the same agent
        assert_eq!(
            messages[0].agent,
            Some(crate::sessions::SharedStr::from("Code Reviewer"))
        );
        assert_eq!(
            messages[1].agent,
            Some(crate::sessions::SharedStr::from("Code Reviewer"))
        );
    }

    #[test]
    fn test_main_session_no_agent_regression() {
        // Non-sidechain (main session) files must produce agent: None
        let content = r#"{"type":"user","timestamp":"2024-12-01T10:00:00.000Z","message":{"content":"Hello"}}
{"type":"assistant","timestamp":"2024-12-01T10:00:01.000Z","requestId":"req_m01","message":{"id":"msg_m01","model":"claude-3-5-sonnet","usage":{"input_tokens":500,"output_tokens":200}}}
{"type":"assistant","timestamp":"2024-12-01T10:00:02.000Z","requestId":"req_m02","message":{"id":"msg_m02","model":"claude-3-5-sonnet","usage":{"input_tokens":600,"output_tokens":250}}}"#;

        let file = create_test_file(content);
        let messages = parse_claude_file(file.path());

        assert_eq!(messages.len(), 2);
        assert_eq!(
            messages[0].agent, None,
            "Main session messages must not have an agent"
        );
        assert_eq!(messages[1].agent, None);
    }

    #[test]
    fn test_main_session_with_is_sidechain_false() {
        // Explicit isSidechain: false should be treated as main session
        let content = r#"{"type":"assistant","isSidechain":false,"timestamp":"2024-12-01T10:00:00.000Z","requestId":"req_001","message":{"id":"msg_001","model":"claude-3-5-sonnet","usage":{"input_tokens":100,"output_tokens":50}}}"#;

        let file = create_test_file(content);
        let messages = parse_claude_file(file.path());

        assert_eq!(messages.len(), 1);
        assert_eq!(
            messages[0].agent, None,
            "isSidechain=false should not set agent"
        );
    }

    #[test]
    fn test_sidechain_dedup_preserves_agent() {
        // Streaming duplicates within a sidechain file should still carry the agent
        let jsonl = r#"{"type":"user","isSidechain":true,"sessionId":"parent-dedup","agentId":"dd1","timestamp":"2024-12-01T10:00:00.000Z","message":{"content":"task"}}
{"type":"assistant","isSidechain":true,"sessionId":"parent-dedup","agentId":"dd1","timestamp":"2024-12-01T10:00:01.000Z","requestId":"req_d1","message":{"id":"msg_d1","model":"claude-3-5-sonnet","usage":{"input_tokens":10,"output_tokens":30}}}
{"type":"assistant","isSidechain":true,"sessionId":"parent-dedup","agentId":"dd1","timestamp":"2024-12-01T10:00:01.100Z","requestId":"req_d1","message":{"id":"msg_d1","model":"claude-3-5-sonnet","usage":{"input_tokens":10,"output_tokens":300}}}"#;

        let (_dir, path) = create_sidechain_files(
            "myproject",
            "parent-dedup",
            "agent-dd1",
            jsonl,
            Some(r#"{"agentType":"architect"}"#),
        );
        let messages = parse_claude_file(&path);

        assert_eq!(
            messages.len(),
            1,
            "Streaming duplicates should collapse to one"
        );
        assert_eq!(
            messages[0].tokens.output, 300,
            "Should keep max output_tokens"
        );
        assert_eq!(
            messages[0].agent,
            Some(crate::sessions::SharedStr::from("Architect")),
            "Deduped message should retain agent"
        );
        assert_eq!(messages[0].session_id, "parent-dedup");
    }

    #[test]
    fn test_sidechain_meta_with_omc_prefix_agent() {
        // Meta file might contain oh-my-claudecode: prefixed agent types
        let jsonl = r#"{"type":"user","isSidechain":true,"sessionId":"parent-omc","agentId":"omc1","timestamp":"2024-12-01T10:00:00.000Z","message":{"content":"task"}}
{"type":"assistant","isSidechain":true,"sessionId":"parent-omc","agentId":"omc1","timestamp":"2024-12-01T10:00:01.000Z","requestId":"req_omc","message":{"id":"msg_omc","model":"claude-3-5-sonnet","usage":{"input_tokens":100,"output_tokens":50}}}"#;

        let (_dir, path) = create_sidechain_files(
            "myproject",
            "parent-omc",
            "agent-omc1",
            jsonl,
            Some(r#"{"agentType":"oh-my-claudecode:code-reviewer"}"#),
        );
        let messages = parse_claude_file(&path);

        assert_eq!(messages.len(), 1);
        assert_eq!(
            messages[0].agent,
            Some(crate::sessions::SharedStr::from("Code Reviewer")),
            "Should strip oh-my-claudecode: prefix and normalize"
        );
    }

    #[test]
    fn test_sidechain_without_session_id_uses_filename() {
        // Edge case: sidechain entry without sessionId should fall back to filename stem
        let jsonl = r#"{"type":"user","isSidechain":true,"agentId":"noid","timestamp":"2024-12-01T10:00:00.000Z","message":{"content":"task"}}
{"type":"assistant","isSidechain":true,"agentId":"noid","timestamp":"2024-12-01T10:00:01.000Z","requestId":"req_no","message":{"id":"msg_no","model":"claude-3-5-sonnet","usage":{"input_tokens":100,"output_tokens":50}}}"#;

        let file = create_test_file(jsonl);
        let messages = parse_claude_file(file.path());

        assert_eq!(messages.len(), 1);
        assert_eq!(
            messages[0].agent,
            Some(crate::sessions::SharedStr::from("Claude Code Subagent")),
            "Still detected as sidechain"
        );
        // session_id should be the file stem (fallback)
        let expected_stem = file
            .path()
            .file_stem()
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();
        assert_eq!(messages[0].session_id, expected_stem);
    }

    // --- Tier 2: parent session tool_use inference tests ---

    #[test]
    fn test_tier2_recovers_agent_from_parent_tool_use() {
        // Nested layout: sidechain without meta, but parent session has matching tool_use
        let temp_dir = tempfile::tempdir().unwrap();
        let project_dir = temp_dir
            .path()
            .join(".claude")
            .join("projects")
            .join("myproject");
        std::fs::create_dir_all(&project_dir).unwrap();

        // Create parent session file with tool_use (Agent) and tool_result (agentId)
        let parent_session_id = "parent-tier2-uuid";
        let parent_content = r#"{"type":"assistant","timestamp":"2024-12-01T10:00:00.000Z","message":{"id":"msg_p1","model":"claude-3-5-sonnet","role":"assistant","content":[{"type":"tool_use","id":"toolu_abc","name":"Agent","input":{"subagent_type":"document-specialist","prompt":"Research something"}}],"usage":{"input_tokens":100,"output_tokens":50}}}
{"type":"user","timestamp":"2024-12-01T10:00:01.000Z","message":{"role":"user","content":[{"tool_use_id":"toolu_abc","type":"tool_result","content":[{"type":"text","text":"Found the docs"},{"type":"text","text":"agentId: t2agent1 (use SendMessage with to: 't2agent1' to continue this agent)\n<usage>total_tokens: 5000</usage>"}]}]}}"#;
        let parent_path = project_dir.join(format!("{}.jsonl", parent_session_id));
        std::fs::write(&parent_path, parent_content).unwrap();

        // Create sidechain file (nested layout, no meta sidecar)
        let subagents_dir = project_dir.join(parent_session_id).join("subagents");
        std::fs::create_dir_all(&subagents_dir).unwrap();
        let sidechain_content = r#"{"type":"user","isSidechain":true,"sessionId":"parent-tier2-uuid","agentId":"t2agent1","timestamp":"2024-12-01T10:00:00.500Z","message":{"content":"Research something"}}
{"type":"assistant","isSidechain":true,"sessionId":"parent-tier2-uuid","agentId":"t2agent1","timestamp":"2024-12-01T10:00:01.000Z","requestId":"req_t2","message":{"id":"msg_t2","model":"claude-3-5-sonnet","usage":{"input_tokens":300,"output_tokens":120}}}"#;
        let sidechain_path = subagents_dir.join("agent-t2agent1.jsonl");
        std::fs::write(&sidechain_path, sidechain_content).unwrap();

        let messages = parse_claude_file(&sidechain_path);

        assert_eq!(messages.len(), 1);
        assert_eq!(
            messages[0].agent,
            Some(crate::sessions::SharedStr::from("Document Specialist")),
            "Tier 2 should recover agent name from parent tool_use"
        );
        assert_eq!(messages[0].session_id, parent_session_id);

        for path in [&parent_path, &sidechain_path] {
            let data = std::fs::read(path).unwrap();
            std::fs::write(
                path.with_extension("jsonl.zst"),
                zstd::encode_all(data.as_slice(), 0).unwrap(),
            )
            .unwrap();
            std::fs::remove_file(path).unwrap();
        }
        let compressed = parse_claude_file(&sidechain_path.with_extension("jsonl.zst"));
        assert_eq!(compressed.len(), 1);
        assert_eq!(compressed[0].agent, messages[0].agent);
        assert_eq!(compressed[0].session_id, parent_session_id);
    }

    #[test]
    fn test_tier2_flat_layout_recovers_agent() {
        // Flat layout: sidechain file in same dir as parent, no meta sidecar
        let temp_dir = tempfile::tempdir().unwrap();
        let project_dir = temp_dir
            .path()
            .join(".claude")
            .join("projects")
            .join("myproject");
        std::fs::create_dir_all(&project_dir).unwrap();

        let parent_session_id = "flat-parent-uuid";
        let parent_content = r#"{"type":"assistant","timestamp":"2024-12-01T10:00:00.000Z","message":{"id":"msg_fp","model":"claude-3-5-sonnet","role":"assistant","content":[{"type":"tool_use","id":"toolu_flat","name":"Agent","input":{"subagent_type":"explore","prompt":"Find files"}}],"usage":{"input_tokens":50,"output_tokens":30}}}
{"type":"user","timestamp":"2024-12-01T10:00:01.000Z","message":{"role":"user","content":[{"tool_use_id":"toolu_flat","type":"tool_result","content":[{"type":"text","text":"agentId: flatagent1 (use SendMessage)"}]}]}}"#;
        std::fs::write(
            project_dir.join(format!("{}.jsonl", parent_session_id)),
            parent_content,
        )
        .unwrap();

        let sidechain_content = r#"{"type":"user","isSidechain":true,"sessionId":"flat-parent-uuid","agentId":"flatagent1","timestamp":"2024-12-01T10:00:00.500Z","message":{"content":"task"}}
{"type":"assistant","isSidechain":true,"sessionId":"flat-parent-uuid","agentId":"flatagent1","timestamp":"2024-12-01T10:00:01.000Z","requestId":"req_flat","message":{"id":"msg_flat","model":"claude-3-5-sonnet","usage":{"input_tokens":100,"output_tokens":50}}}"#;
        std::fs::write(
            project_dir.join("agent-flatagent1.jsonl"),
            sidechain_content,
        )
        .unwrap();

        let messages = parse_claude_file(&project_dir.join("agent-flatagent1.jsonl"));

        assert_eq!(messages.len(), 1);
        assert_eq!(
            messages[0].agent,
            Some(crate::sessions::SharedStr::from("Explore")),
            "Tier 2 should work for flat layout too"
        );
    }

    #[test]
    fn test_tier1_takes_precedence_over_tier2() {
        // When meta sidecar exists, Tier 1 wins even if parent has a different subagent_type
        let temp_dir = tempfile::tempdir().unwrap();
        let project_dir = temp_dir
            .path()
            .join(".claude")
            .join("projects")
            .join("myproject");
        std::fs::create_dir_all(&project_dir).unwrap();

        let parent_session_id = "precedence-parent";
        let parent_content = r#"{"type":"assistant","timestamp":"2024-12-01T10:00:00.000Z","message":{"id":"msg_prec","model":"claude-3-5-sonnet","role":"assistant","content":[{"type":"tool_use","id":"toolu_prec","name":"Agent","input":{"subagent_type":"wrong-type","prompt":"task"}}],"usage":{"input_tokens":50,"output_tokens":30}}}
{"type":"user","timestamp":"2024-12-01T10:00:01.000Z","message":{"role":"user","content":[{"tool_use_id":"toolu_prec","type":"tool_result","content":[{"type":"text","text":"agentId: precagent1 done"}]}]}}"#;
        std::fs::write(
            project_dir.join(format!("{}.jsonl", parent_session_id)),
            parent_content,
        )
        .unwrap();

        let subagents_dir = project_dir.join(parent_session_id).join("subagents");
        std::fs::create_dir_all(&subagents_dir).unwrap();

        let sidechain_content = r#"{"type":"user","isSidechain":true,"sessionId":"precedence-parent","agentId":"precagent1","timestamp":"2024-12-01T10:00:00.500Z","message":{"content":"task"}}
{"type":"assistant","isSidechain":true,"sessionId":"precedence-parent","agentId":"precagent1","timestamp":"2024-12-01T10:00:01.000Z","requestId":"req_prec","message":{"id":"msg_prec2","model":"claude-3-5-sonnet","usage":{"input_tokens":100,"output_tokens":50}}}"#;
        std::fs::write(
            subagents_dir.join("agent-precagent1.jsonl"),
            sidechain_content,
        )
        .unwrap();
        std::fs::write(
            subagents_dir.join("agent-precagent1.meta.json"),
            r#"{"agentType":"code-reviewer"}"#,
        )
        .unwrap();

        let messages = parse_claude_file(&subagents_dir.join("agent-precagent1.jsonl"));

        assert_eq!(messages.len(), 1);
        assert_eq!(
            messages[0].agent,
            Some(crate::sessions::SharedStr::from("Code Reviewer")),
            "Tier 1 (meta sidecar) should take precedence over Tier 2 (parent lookup)"
        );
    }

    #[test]
    fn test_extract_agent_id_from_text() {
        assert_eq!(
            extract_agent_id_from_text(
                "agentId: a8f80f8f33163def2 (use SendMessage with to: 'a8f80f8f33163def2')"
            ),
            Some("a8f80f8f33163def2".to_string())
        );
        assert_eq!(
            extract_agent_id_from_text("agentId: abc123\n<usage>total_tokens: 5000</usage>"),
            Some("abc123".to_string())
        );
        assert_eq!(extract_agent_id_from_text("no agent id here"), None);
        assert_eq!(
            extract_agent_id_from_text("agentId: "),
            None,
            "Empty agent id should return None"
        );
    }

    #[test]
    fn test_sidechain_agent_id_from_stem_extracts_aside_question_suffix() {
        assert_eq!(
            sidechain_agent_id_from_stem("agent-aside_question-0320a3d71bc1d01e"),
            Some("0320a3d71bc1d01e".to_string())
        );
        assert_eq!(
            sidechain_agent_id_from_stem("agent-flatagent1"),
            Some("flatagent1".to_string())
        );
    }

    #[test]
    fn test_tier2_uses_entry_agent_id_when_filename_prefix_differs() {
        let temp_dir = tempfile::tempdir().unwrap();
        let project_dir = temp_dir
            .path()
            .join(".claude")
            .join("projects")
            .join("myproject");
        std::fs::create_dir_all(&project_dir).unwrap();

        let parent_session_id = "aside-parent-uuid";
        let parent_content = r#"{"type":"assistant","timestamp":"2024-12-01T10:00:00.000Z","message":{"id":"msg_aside_parent","model":"claude-3-5-sonnet","role":"assistant","content":[{"type":"tool_use","id":"toolu_aside","name":"Agent","input":{"subagent_type":"writer","prompt":"Summarize findings"}}],"usage":{"input_tokens":50,"output_tokens":30}}}
{"type":"user","timestamp":"2024-12-01T10:00:01.000Z","message":{"role":"user","content":[{"tool_use_id":"toolu_aside","type":"tool_result","content":[{"type":"text","text":"agentId: 0320a3d71bc1d01e (use SendMessage)"}]}]}}"#;
        std::fs::write(
            project_dir.join(format!("{}.jsonl", parent_session_id)),
            parent_content,
        )
        .unwrap();

        let subagents_dir = project_dir.join(parent_session_id).join("subagents");
        std::fs::create_dir_all(&subagents_dir).unwrap();
        let sidechain_content = r#"{"type":"user","isSidechain":true,"sessionId":"aside-parent-uuid","agentId":"0320a3d71bc1d01e","timestamp":"2024-12-01T10:00:00.500Z","message":{"content":"task"}}
{"type":"assistant","isSidechain":true,"sessionId":"aside-parent-uuid","agentId":"0320a3d71bc1d01e","timestamp":"2024-12-01T10:00:01.000Z","requestId":"req_aside","message":{"id":"msg_aside","model":"claude-3-5-sonnet","usage":{"input_tokens":100,"output_tokens":50}}}"#;
        let sidechain_path = subagents_dir.join("agent-aside_question-0320a3d71bc1d01e.jsonl");
        std::fs::write(&sidechain_path, sidechain_content).unwrap();

        let messages = parse_claude_file(&sidechain_path);

        assert_eq!(messages.len(), 1);
        assert_eq!(
            messages[0].agent,
            Some(crate::sessions::SharedStr::from("Writer"))
        );
    }

    #[test]
    fn test_parent_subagent_lookup_cache_reuses_parsed_parent_results() {
        let temp_dir = tempfile::tempdir().unwrap();
        let parent_path = temp_dir.path().join("parent.jsonl");
        let initial_parent = r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"toolu_a","name":"Agent","input":{"subagent_type":"explore"}},{"type":"tool_use","id":"toolu_b","name":"Agent","input":{"subagent_type":"executor"}}]}}
{"type":"user","message":{"content":[{"tool_use_id":"toolu_a","type":"tool_result","content":[{"type":"text","text":"agentId: cacheA"}]},{"tool_use_id":"toolu_b","type":"tool_result","content":[{"type":"text","text":"agentId: cacheB"}]}]}}"#;
        std::fs::write(&parent_path, initial_parent).unwrap();

        let mut parent_cache = ParentSubagentTypeCache::new();
        assert_eq!(
            lookup_subagent_type_in_parent(&parent_path, "cacheA", &mut parent_cache),
            Some("explore".to_string())
        );

        std::fs::write(
            &parent_path,
            r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"toolu_b","name":"Agent","input":{"subagent_type":"writer"}}]}}"#,
        )
        .unwrap();

        assert_eq!(
            lookup_subagent_type_in_parent(&parent_path, "cacheB", &mut parent_cache),
            Some("executor".to_string())
        );
    }

    #[test]
    fn test_tier2_multiple_agents_in_same_parent() {
        // Parent spawns multiple agents; each sidechain should get the correct type
        let temp_dir = tempfile::tempdir().unwrap();
        let project_dir = temp_dir
            .path()
            .join(".claude")
            .join("projects")
            .join("myproject");
        std::fs::create_dir_all(&project_dir).unwrap();

        let parent_session_id = "multi-agent-parent";
        let parent_content = r#"{"type":"assistant","timestamp":"2024-12-01T10:00:00.000Z","message":{"id":"msg_ma1","model":"claude-3-5-sonnet","role":"assistant","content":[{"type":"tool_use","id":"toolu_m1","name":"Agent","input":{"subagent_type":"explore","prompt":"find files"}}],"usage":{"input_tokens":50,"output_tokens":30}}}
{"type":"user","timestamp":"2024-12-01T10:00:01.000Z","message":{"role":"user","content":[{"tool_use_id":"toolu_m1","type":"tool_result","content":[{"type":"text","text":"agentId: multiA1 done"}]}]}}
{"type":"assistant","timestamp":"2024-12-01T10:00:02.000Z","message":{"id":"msg_ma2","model":"claude-3-5-sonnet","role":"assistant","content":[{"type":"tool_use","id":"toolu_m2","name":"Agent","input":{"subagent_type":"executor","prompt":"implement feature"}}],"usage":{"input_tokens":60,"output_tokens":40}}}
{"type":"user","timestamp":"2024-12-01T10:00:03.000Z","message":{"role":"user","content":[{"tool_use_id":"toolu_m2","type":"tool_result","content":[{"type":"text","text":"agentId: multiB2 done"}]}]}}"#;
        std::fs::write(
            project_dir.join(format!("{}.jsonl", parent_session_id)),
            parent_content,
        )
        .unwrap();

        let subagents_dir = project_dir.join(parent_session_id).join("subagents");
        std::fs::create_dir_all(&subagents_dir).unwrap();

        let make_sidechain = |agent_id: &str| {
            format!(
                r#"{{"type":"user","isSidechain":true,"sessionId":"{parent_session_id}","agentId":"{agent_id}","timestamp":"2024-12-01T10:00:00.500Z","message":{{"content":"task"}}}}
{{"type":"assistant","isSidechain":true,"sessionId":"{parent_session_id}","agentId":"{agent_id}","timestamp":"2024-12-01T10:00:01.000Z","requestId":"req_{agent_id}","message":{{"id":"msg_{agent_id}","model":"claude-3-5-sonnet","usage":{{"input_tokens":100,"output_tokens":50}}}}}}"#
            )
        };

        std::fs::write(
            subagents_dir.join("agent-multiA1.jsonl"),
            make_sidechain("multiA1"),
        )
        .unwrap();
        std::fs::write(
            subagents_dir.join("agent-multiB2.jsonl"),
            make_sidechain("multiB2"),
        )
        .unwrap();

        let msgs_a = parse_claude_file(&subagents_dir.join("agent-multiA1.jsonl"));
        let msgs_b = parse_claude_file(&subagents_dir.join("agent-multiB2.jsonl"));

        assert_eq!(
            msgs_a[0].agent,
            Some(crate::sessions::SharedStr::from("Explore")),
            "First agent should be explore"
        );
        assert_eq!(
            msgs_b[0].agent,
            Some(crate::sessions::SharedStr::from("Executor")),
            "Second agent should be executor"
        );
    }

    #[test]
    fn test_merge_message_completeness_prefers_the_cache_bearing_copy_for_input() {
        // Cross-file/cache dedup (#1392 review): a bare prompt snapshot restored
        // from another file must not max its whole-prompt `input` against a
        // split copy's uncached remainder, in either merge direction.
        let message = |input: i64, cache_read: i64, output: i64| {
            UnifiedMessage::new(
                "claude",
                "claude-3-5-sonnet",
                "anthropic",
                "session",
                1_733_011_200_000,
                TokenBreakdown {
                    input,
                    output,
                    cache_read,
                    ..Default::default()
                },
                0.0,
            )
        };

        let mut split = message(265, 42_000, 120);
        merge_message_completeness(&mut split, &message(42_494, 0, 0));
        assert_eq!(split.tokens.input, 265);
        assert_eq!(split.tokens.cache_read, 42_000);
        assert_eq!(split.tokens.output, 120);

        let mut snapshot = message(42_494, 0, 0);
        merge_message_completeness(&mut snapshot, &message(265, 42_000, 120));
        assert_eq!(snapshot.tokens.input, 265);
        assert_eq!(snapshot.tokens.cache_read, 42_000);

        // Units agree on both sides: per-field max still decides.
        let mut both = message(100, 500, 0);
        merge_message_completeness(&mut both, &message(300, 400, 0));
        assert_eq!(both.tokens.input, 300);
        let mut neither = message(10, 0, 0);
        merge_message_completeness(&mut neither, &message(50, 0, 0));
        assert_eq!(neither.tokens.input, 50);

        // A cache-bearing copy silent about input (parsed as 0) must not erase
        // a snapshot's real input, in either direction.
        let mut silent = message(0, 42_000, 120);
        merge_message_completeness(&mut silent, &message(42_494, 0, 0));
        assert_eq!(silent.tokens.input, 42_494);
        let mut snapshot_first = message(42_494, 0, 0);
        merge_message_completeness(&mut snapshot_first, &message(0, 42_000, 120));
        assert_eq!(snapshot_first.tokens.input, 42_494);
        assert_eq!(snapshot_first.tokens.cache_read, 42_000);
    }

    #[test]
    fn test_deduplication_prefers_split_over_prompt_snapshot() {
        // A response carrying a thinking block is written as one entry per
        // content block. The thinking entry has no cache keys and counts the
        // whole prompt as input_tokens; the text entry has the real split. The
        // uncached remainder must win, otherwise `input` describes the whole
        // prompt while `cache_read` describes only the cached part of it.
        let content = r#"{"type":"assistant","apiBlockIndex":0,"timestamp":"2024-12-01T10:00:00.000Z","requestId":"req_001","message":{"id":"msg_001","model":"claude-3-5-sonnet","content":[{"type":"thinking","thinking":"..."}],"usage":{"input_tokens":42494,"output_tokens":0}}}
{"type":"assistant","apiBlockIndex":1,"timestamp":"2024-12-01T10:00:00.100Z","requestId":"req_001","message":{"id":"msg_001","model":"claude-3-5-sonnet","content":[{"type":"text","text":"..."}],"usage":{"input_tokens":265,"output_tokens":120,"cache_read_input_tokens":42000,"cache_creation_input_tokens":0}}}"#;

        let file = create_test_file(content);
        let messages = parse_claude_file(file.path());

        assert_eq!(messages.len(), 1, "Duplicates should collapse to one entry");
        assert_eq!(
            messages[0].tokens.input, 265,
            "input should be the uncached remainder, not the snapshot's whole prompt"
        );
        assert_eq!(messages[0].tokens.cache_read, 42000);
        assert_eq!(messages[0].tokens.output, 120);
    }

    #[test]
    fn test_deduplication_prefers_split_over_prompt_snapshot_when_snapshot_is_last() {
        // Same pair as above with the entries swapped. The result must not depend
        // on which content block the transcript happens to write first.
        let content = r#"{"type":"assistant","apiBlockIndex":1,"timestamp":"2024-12-01T10:00:00.000Z","requestId":"req_001","message":{"id":"msg_001","model":"claude-3-5-sonnet","content":[{"type":"text","text":"..."}],"usage":{"input_tokens":265,"output_tokens":120,"cache_read_input_tokens":42000,"cache_creation_input_tokens":0}}}
{"type":"assistant","apiBlockIndex":0,"timestamp":"2024-12-01T10:00:00.100Z","requestId":"req_001","message":{"id":"msg_001","model":"claude-3-5-sonnet","content":[{"type":"thinking","thinking":"..."}],"usage":{"input_tokens":42494,"output_tokens":0}}}"#;

        let file = create_test_file(content);
        let messages = parse_claude_file(file.path());

        assert_eq!(messages.len(), 1, "Duplicates should collapse to one entry");
        assert_eq!(
            messages[0].tokens.input, 265,
            "A later cache-less snapshot must not raise input"
        );
        assert_eq!(messages[0].tokens.cache_read, 42000);
        assert_eq!(messages[0].tokens.output, 120);
    }

    #[test]
    fn test_deduplication_keeps_max_input_when_no_entry_reports_cache_split() {
        // No entry reports the split, so there is nothing to prefer and the
        // per-field max still decides. Providers that never report cache keys
        // must keep their streaming behaviour.
        let content = r#"{"type":"assistant","timestamp":"2024-12-01T10:00:00.000Z","requestId":"req_001","message":{"id":"msg_001","model":"some-local-model","usage":{"input_tokens":10,"output_tokens":5}}}
{"type":"assistant","timestamp":"2024-12-01T10:00:00.100Z","requestId":"req_001","message":{"id":"msg_001","model":"some-local-model","usage":{"input_tokens":50,"output_tokens":5}}}"#;

        let file = create_test_file(content);
        let messages = parse_claude_file(file.path());

        assert_eq!(messages.len(), 1);
        assert_eq!(
            messages[0].tokens.input, 50,
            "Without a reported split the max should still win"
        );
    }

    #[test]
    fn test_deduplication_treats_zero_valued_cache_keys_as_a_reported_split() {
        // A prompt that never reached the cache minimum is reported with
        // explicit zeroes, not nulls. Those entries do describe the split, so
        // the per-field max stays in charge.
        let content = r#"{"type":"assistant","timestamp":"2024-12-01T10:00:00.000Z","requestId":"req_001","message":{"id":"msg_001","model":"claude-3-5-sonnet","usage":{"input_tokens":30,"output_tokens":5,"cache_read_input_tokens":0,"cache_creation_input_tokens":0}}}
{"type":"assistant","timestamp":"2024-12-01T10:00:00.100Z","requestId":"req_001","message":{"id":"msg_001","model":"claude-3-5-sonnet","usage":{"input_tokens":30,"output_tokens":5,"cache_read_input_tokens":0,"cache_creation_input_tokens":0}}}"#;

        let file = create_test_file(content);
        let messages = parse_claude_file(file.path());

        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].tokens.input, 30);
        assert_eq!(messages[0].tokens.cache_read, 0);
    }

    #[test]
    fn test_deduplication_keeps_input_when_a_split_entry_omits_input_tokens() {
        // The second entry reports the cache split but says nothing about
        // input_tokens. Silence is not a claim of a zero remainder, so the
        // stored value stands rather than being overwritten with 0.
        let content = r#"{"type":"assistant","timestamp":"2024-12-01T10:00:00.000Z","requestId":"req_001","message":{"id":"msg_001","model":"claude-3-5-sonnet","usage":{"input_tokens":42494,"output_tokens":0}}}
{"type":"assistant","timestamp":"2024-12-01T10:00:00.100Z","requestId":"req_001","message":{"id":"msg_001","model":"claude-3-5-sonnet","usage":{"output_tokens":120,"cache_read_input_tokens":42000,"cache_creation_input_tokens":0}}}"#;

        let file = create_test_file(content);
        let messages = parse_claude_file(file.path());

        assert_eq!(messages.len(), 1);
        assert_eq!(
            messages[0].tokens.input, 42494,
            "An entry that omits input_tokens must not zero the stored value"
        );
        assert_eq!(messages[0].tokens.cache_read, 42000);
        assert_eq!(messages[0].tokens.output, 120);
    }
}

#[cfg(test)]
mod advisor_usage_tests {
    use super::*;
    use serde_json::json;
    use std::io::Write;

    fn fixture() -> Value {
        // Public, trimmed transcript from #1386; main iterations sum to top-level usage.
        json!({
            "type": "assistant", "timestamp": "2026-10-02T20:10:51.000Z",
            "requestId": "req_adv", "sessionId": "repro",
            "message": {"id": "msg_adv", "model": "claude-opus-5-5", "usage": {
                "input_tokens": 4, "output_tokens": 779,
                "cache_read_input_tokens": 224791, "cache_creation_input_tokens": 1763,
                "iterations": [
                    {"type": "message", "input_tokens": 2, "output_tokens": 351,
                     "cache_read_input_tokens": 112066, "cache_creation_input_tokens": 659},
                    {"type": "advisor_message", "model": "claude-fable-5-1",
                     "input_tokens": 114995, "output_tokens": 2343,
                     "cache_read_input_tokens": 0, "cache_creation_input_tokens": 0},
                    {"type": "message", "input_tokens": 2, "output_tokens": 428,
                     "cache_read_input_tokens": 112725, "cache_creation_input_tokens": 1104}
                ]
            }}
        })
    }

    fn parse(records: &[Value]) -> Vec<UnifiedMessage> {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join(".claude/projects/-tmp-repro/repro.jsonl");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            records
                .iter()
                .map(Value::to_string)
                .collect::<Vec<_>>()
                .join("\n"),
        )
        .unwrap();
        parse_claude_file(&path)
    }

    #[test]
    fn authoritative_advisor_keeps_its_recorded_amount_and_identity() {
        for cost in [0.0, 7.25] {
            let parent = UnifiedMessage::new(
                "claude",
                "parent-model",
                "anthropic",
                "s",
                1,
                TokenBreakdown::default(),
                0.0,
            )
            .with_billing(
                Some("anthropic"),
                super::super::BillingIdentityOrigin::ExplicitRecord,
            );
            let mut advisor = UnifiedMessage::new(
                "claude",
                "advisor-model",
                "vertex",
                "s",
                1,
                TokenBreakdown::default(),
                cost,
            )
            .with_billing(
                Some("vertex"),
                super::super::BillingIdentityOrigin::ExplicitRecord,
            );
            advisor.dedup_key = Some("msg:req:advisor:0".into());
            advisor.message_count = 0;
            advisor.mark_provider_reported_cost();
            let original = advisor.clone();
            let mut messages = vec![parent, advisor];
            messages[0].dedup_key = Some("msg:req".into());
            assert!(reconcile_advisor_billing(&mut messages).is_empty());
            assert_eq!(messages[1], original);
        }
    }

    #[test]
    fn advisor_usage_is_attributed_without_recounting_main_iterations() {
        let user = json!({"type": "user", "timestamp": "2026-10-02T20:10:50.000Z",
                          "message": {"content": "review this"}});
        let messages = parse(&[user, fixture()]);
        assert_eq!(messages.len(), 2);
        let main = &messages[0];
        assert_eq!(
            (
                main.tokens.input,
                main.tokens.output,
                main.tokens.cache_read,
                main.tokens.cache_write
            ),
            (4, 779, 224791, 1763)
        );
        assert_eq!(main.message_count, 1);
        assert!(main.is_turn_start);
        assert_eq!(main.duration_ms, Some(1000));
        let advisor = &messages[1];
        assert_eq!(advisor.model_id, "claude-fable-5-1");
        assert_eq!(advisor.provider_id, "anthropic");
        assert_eq!(
            (advisor.tokens.input, advisor.tokens.output),
            (114995, 2343)
        );
        assert_eq!(
            advisor.dedup_key.as_deref(),
            Some("msg_adv:req_adv:advisor:1")
        );
        assert!(dedup_key_is_globally_stable(
            advisor.dedup_key.as_deref().unwrap()
        ));
        assert_eq!(advisor.timestamp, main.timestamp);
        assert_eq!(advisor.workspace_key, main.workspace_key);
        assert_eq!(advisor.session_id, main.session_id);
        assert_eq!(advisor.message_count, 0);
        assert!(!advisor.is_turn_start);
        assert_eq!(advisor.duration_ms, None);
    }

    #[test]
    fn advisor_usage_on_later_sidechain_duplicate_merges_complete_tokens() {
        let mut completed = fixture();
        completed["isSidechain"] = json!(true);
        let mut first = completed.clone();
        first["message"]["usage"]
            .as_object_mut()
            .unwrap()
            .remove("iterations");
        let mut partial = completed.clone();
        partial["message"]["usage"]["iterations"][1]["output_tokens"] = json!(100);
        partial["message"]["usage"]["iterations"][1]["cache_creation"] =
            json!({"ephemeral_1h_input_tokens": 30});
        completed["message"]["usage"]["iterations"][1]["cache_creation_input_tokens"] = json!(40);
        let messages = parse(&[first, partial, completed.clone(), completed]);
        assert_eq!(messages.len(), 2);
        let advisor = &messages[1];
        assert_eq!(
            (
                advisor.tokens.input,
                advisor.tokens.output,
                advisor.tokens.cache_write,
                advisor.tokens.cache_write_1h
            ),
            (114995, 2343, 40, 30)
        );
        assert_eq!(advisor.agent, messages[0].agent);
        assert!(advisor.agent.is_some());
        assert_eq!(advisor.session_id, "repro");
        assert_eq!(advisor.duration_ms, None);
    }

    #[test]
    fn advisor_usage_keeps_separate_calls_for_same_model_and_missing_request_id() {
        let mut record = fixture();
        record.as_object_mut().unwrap().remove("requestId");
        record["message"]["usage"]["iterations"] = json!([
            {"type": "advisor_message", "model": "claude-opus-5-5", "input_tokens": 10, "output_tokens": 2},
            {"type": "advisor_message", "model": "claude-opus-5-5", "input_tokens": 20, "output_tokens": 3}
        ]);
        let messages = parse(&[record.clone(), record]);
        assert_eq!(messages.len(), 3);
        assert_eq!(messages.iter().map(|m| m.tokens.input).sum::<i64>(), 34);
        assert_eq!(messages.iter().map(|m| m.tokens.output).sum::<i64>(), 784);
        assert_eq!(messages.iter().map(|m| m.message_count).sum::<i32>(), 1);
        assert_eq!(
            messages[1].dedup_key.as_deref(),
            Some("message:msg_adv:advisor:0")
        );
        assert_eq!(
            messages[2].dedup_key.as_deref(),
            Some("message:msg_adv:advisor:1")
        );
    }

    fn assert_advisor_billing_follows_parent(
        session_provider: Option<&str>,
        providers: &[Option<&str>],
        expected_provider: Option<&str>,
    ) {
        for repeat_advisor in [true, false] {
            let dir = tempfile::TempDir::new().unwrap();
            let config_dir = if let Some(provider) = session_provider {
                let variant_dir = dir.path().join(".cc-mirror/advisor");
                let config_dir = variant_dir.join("config");
                std::fs::create_dir_all(&config_dir).unwrap();
                std::fs::write(
                    variant_dir.join("variant.json"),
                    json!({"name": "advisor", "provider": provider, "configDir": config_dir})
                        .to_string(),
                )
                .unwrap();
                config_dir
            } else {
                dir.path().join(".claude")
            };
            let path = config_dir.join("projects/-tmp-repro/repro.jsonl");
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            let lines: Vec<String> = providers
                .iter()
                .enumerate()
                .map(|(index, provider)| {
                    let mut record = fixture();
                    if let Some(provider) = provider {
                        record["message"]["providerId"] = json!(provider);
                    }
                    record["message"]["usage"]["output_tokens"] = json!(779 + index);
                    record["message"]["usage"]["iterations"][1]["output_tokens"] =
                        json!(2343 + index);
                    if !repeat_advisor && index > 0 {
                        record["message"]["usage"]
                            .as_object_mut()
                            .unwrap()
                            .remove("iterations");
                    }
                    format!("{record}\n")
                })
                .collect();
            std::fs::write(&path, lines.concat()).unwrap();
            let full = parse_claude_file_with_checkpoint(&path, Some(dir.path()));
            assert_eq!(full.messages.len(), 2);
            let parent = &full.messages[0];
            let advisor = &full.messages[1];
            assert_eq!(
                parent.billing_identity,
                crate::sessions::BillingIdentity::from_explicit(
                    expected_provider,
                    crate::sessions::BillingIdentityOrigin::ExplicitRecord,
                )
            );
            assert_eq!(advisor.billing_identity, parent.billing_identity);
            assert_eq!(parent.tokens.output, 778 + providers.len() as i64);
            assert_eq!(advisor.tokens.input, 114995);
            assert_eq!(
                advisor.tokens.output,
                if repeat_advisor {
                    2342 + providers.len() as i64
                } else {
                    2343
                }
            );
            assert_eq!(advisor.pricing_context().raw_model, "claude-fable-5-1");
            assert_eq!(advisor.cost, 0.0);
            assert_eq!(advisor.cost_source, crate::sessions::CostSource::Unknown);
            assert_eq!(parent.message_count, 1);
            assert_eq!(advisor.message_count, 0);
            assert_eq!(advisor.duration_ms, None);

            for cut in 1..lines.len() {
                std::fs::write(&path, lines[..cut].concat()).unwrap();
                let prefix = parse_claude_file_with_checkpoint(&path, Some(dir.path()));
                let checkpoint: ClaudeCheckpoint =
                    bincode::deserialize(&bincode::serialize(&prefix.checkpoint.unwrap()).unwrap())
                        .unwrap();
                std::fs::OpenOptions::new()
                    .append(true)
                    .open(&path)
                    .unwrap()
                    .write_all(lines[cut..].concat().as_bytes())
                    .unwrap();
                let resumed =
                    resume_claude_file(&path, Some(dir.path()), &checkpoint, &prefix.messages)
                        .unwrap();
                assert_eq!(resumed.messages, full.messages, "cut={cut}");
                assert_eq!(resumed.checkpoint, full.checkpoint, "cut={cut}");
            }
        }
    }

    #[test]
    fn advisor_billing_identity_promotes_unknown_on_duplicate() {
        assert_advisor_billing_follows_parent(None, &[None, Some("vertex"), None], Some("vertex"));
    }

    #[test]
    fn advisor_billing_identity_replaces_session_channel_on_duplicate() {
        assert_advisor_billing_follows_parent(
            Some("anthropic"),
            &[None, Some("vertex"), None],
            Some("vertex"),
        );
    }

    #[test]
    fn advisor_billing_identity_conflict_stays_unknown_on_duplicate() {
        for providers in [
            [Some("anthropic"), Some("vertex"), Some("anthropic")],
            [Some("vertex"), Some("anthropic"), Some("vertex")],
        ] {
            assert_advisor_billing_follows_parent(None, &providers, None);
        }
    }

    #[test]
    fn advisor_usage_does_not_invalidate_parent_for_unknown_or_malformed_iterations() {
        for iterations in [
            Value::Null,
            json!({"future": true}),
            json!([
                {"type": "message", "input_tokens": "unknown"},
                {"type": "advisor_message", "model": "claude-fable-5-1", "input_tokens": "unknown"},
                {"type": "advisor_message", "input_tokens": 100},
                {"type": "advisor_message", "model": "<synthetic>", "input_tokens": 100}
            ]),
        ] {
            let mut record = fixture();
            record["message"]["usage"]["iterations"] = iterations;
            let messages = parse(&[record]);
            assert_eq!(messages.len(), 1);
            assert_eq!(
                (messages[0].tokens.input, messages[0].tokens.output),
                (4, 779)
            );
        }
        let mut record = fixture();
        record["message"]["usage"]
            .as_object_mut()
            .unwrap()
            .remove("iterations");
        assert_eq!(parse(&[record]).len(), 1);
    }
}

#[cfg(test)]
mod resume_tests {
    use super::*;
    use std::io::Write;
    use tempfile::TempDir;

    /// One line of every shape the parse loop carries state across: a human
    /// turn, a response streamed in two lines whose 1-hour split arrives before
    /// its total, a summary row, a tool result with explicit tokens and a later
    /// duplicate of it, a `<synthetic>` notice and the model-less tool result it
    /// suppresses, a response with an advisor iteration, a blank line, CRLF, a
    /// line that is not JSON and one that is not UTF-8.
    fn fixture_lines() -> Vec<Vec<u8>> {
        [
            r#"{"type":"user","timestamp":"2026-10-01T10:00:00.000Z","message":{"role":"user","content":"hello"}}"#,
            r#"{"type":"assistant","timestamp":"2026-10-01T10:00:01.000Z","requestId":"req_a","message":{"id":"msg_a","model":"claude-sonnet-4-5","usage":{"input_tokens":3,"output_tokens":1,"cache_creation":{"ephemeral_5m_input_tokens":0,"ephemeral_1h_input_tokens":500}}}}"#,
            r#"{"type":"assistant","timestamp":"2026-10-01T10:00:04.000Z","requestId":"req_a","message":{"id":"msg_a","model":"claude-sonnet-4-5","usage":{"input_tokens":3,"output_tokens":50,"cache_read_input_tokens":10,"cache_creation_input_tokens":800}}}"#,
            r#"{"type":"summary","summary":"a summary","leafUuid":"leaf-1"}"#,
            r#"{"type":"user","timestamp":"2026-10-01T10:00:05.000Z","message":{"model":"claude-sonnet-4-5","content":[{"type":"tool_result","tool_use_id":"toolu_1","tool_output":{"output":"abc","input_tokens":3}}]}}"#,
            r#"{"type":"assistant","timestamp":"2026-10-01T10:00:06.000Z","message":{"id":"msg_syn","model":"<synthetic>","usage":{"input_tokens":0,"output_tokens":0}}}"#,
            r#"{"type":"user","timestamp":"2026-10-01T10:00:07.000Z","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_2","content":"XXXXXXXX"}]}}"#,
            "",
            r#"{"type":"user","timestamp":"2026-10-01T10:01:00.000Z","message":{"role":"user","content":"next"}}"#,
            r#"{"type":"assistant","timestamp":"2026-10-01T10:01:02.000Z","requestId":"req_b","message":{"id":"msg_b","model":"claude-opus-5-5","usage":{"input_tokens":4,"output_tokens":10,"iterations":[{"type":"message","input_tokens":4,"output_tokens":10},{"type":"advisor_message","model":"claude-fable-5-1","input_tokens":100,"output_tokens":5}]}}}"#,
            "{not json",
            r#"{"type":"assistant","timestamp":"2026-10-01T10:01:03.000Z","requestId":"req_b","message":{"id":"msg_b","model":"claude-opus-5-5","usage":{"input_tokens":4,"output_tokens":20,"iterations":[{"type":"message","input_tokens":4,"output_tokens":20},{"type":"advisor_message","model":"claude-fable-5-1","input_tokens":100,"output_tokens":9}]}}}"#,
            r#"{"type":"assistant","timestamp":"2026-10-01T10:01:09.000Z","message":{"id":"msg_c","model":"claude-sonnet-4-5","usage":{"input_tokens":7,"output_tokens":8}}}"#,
            r#"{"type":"user","timestamp":"2026-10-01T10:01:10.000Z","message":{"model":"claude-sonnet-4-5","content":[{"type":"tool_result","tool_use_id":"toolu_1","tool_output":{"output":"abc","input_tokens":9}}]}}"#,
        ]
        .iter()
        .enumerate()
        .map(|(index, line)| {
            let mut bytes = line.as_bytes().to_vec();
            bytes.extend_from_slice(if index == 3 { b"\r\n" } else { b"\n" });
            bytes
        })
        .chain(std::iter::once(b"\xff\xfe not utf-8\n".to_vec()))
        .collect()
    }

    fn transcript_path(dir: &TempDir) -> std::path::PathBuf {
        let path = dir
            .path()
            .join(".claude")
            .join("projects")
            .join("-tmp-demo")
            .join("session.jsonl");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        path
    }

    fn append(path: &Path, lines: &[Vec<u8>]) {
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .unwrap();
        for line in lines {
            file.write_all(line).unwrap();
        }
    }

    #[test]
    fn billing_conflict_survives_checkpoint_roundtrip_and_repeated_known_record() {
        for providers in [
            &[Some("vertex"), Some("anthropic"), Some("vertex")][..],
            &[Some("anthropic"), Some("vertex"), Some("anthropic")],
            &[Some("vertex"), None, Some("anthropic"), Some("vertex")],
            &[
                None,
                Some("anthropic"),
                Some("vertex"),
                None,
                Some("anthropic"),
            ],
            &[Some("vertex"), None, Some("vertex")],
            &[None, Some("vertex"), None],
            &[None, None, None],
        ] {
            let lines: Vec<Vec<u8>> = providers
                .iter()
                .enumerate()
                .map(|(n, provider)| {
                    let mut row = serde_json::json!({
                        "type": "assistant", "timestamp": format!("2026-10-01T10:00:0{}Z", n + 1),
                        "requestId": "req", "message": { "id": "msg", "model": "claude-sonnet-4.6",
                        "usage": { "input_tokens": 10, "output_tokens": n + 1 } }
                    });
                    if let Some(provider) = provider {
                        row["message"]["providerId"] = (*provider).into();
                    }
                    format!("{row}\n").into_bytes()
                })
                .collect();
            for cut in 1..lines.len() {
                let dir = TempDir::new().unwrap();
                let path = transcript_path(&dir);
                append(&path, &lines[..cut]);
                let first = parse_claude_file_with_checkpoint(&path, None);
                let checkpoint: ClaudeCheckpoint =
                    bincode::deserialize(&bincode::serialize(&first.checkpoint.unwrap()).unwrap())
                        .unwrap();
                append(&path, &lines[cut..]);
                let resumed =
                    resume_claude_file(&path, None, &checkpoint, &first.messages).unwrap();
                let full = parse_claude_file_with_checkpoint(&path, None);
                assert_eq!(resumed.messages, full.messages, "{providers:?}, cut={cut}");
                assert_eq!(resumed.checkpoint, full.checkpoint);
                assert_eq!(resumed.messages.len(), 1);
                assert_eq!(resumed.messages[0].tokens.output, providers.len() as i64);
                assert_eq!(
                    resumed.messages[0].pricing_model_id.as_deref(),
                    Some("claude-sonnet-4.6")
                );
                let known: std::collections::BTreeSet<_> =
                    providers.iter().flatten().copied().collect();
                let expected_id = if known.len() == 1 {
                    known.first().copied()
                } else {
                    None
                };
                assert_eq!(resumed.messages[0].billing_identity.id(), expected_id);
                if !checkpoint.state.billing_conflicts.is_empty() {
                    let mut tampered = checkpoint;
                    assert!(!tampered.state.billing_conflicts.is_empty());
                    tampered.state.billing_conflicts.clear();
                    assert!(
                        !tampered.has_valid_integrity(),
                        "conflict memory is integrity protected"
                    );
                    assert!(resume_claude_file(&path, None, &tampered, &first.messages).is_none());
                }
            }
        }
    }

    #[test]
    fn test_resume_from_every_line_boundary_matches_a_full_parse() {
        let lines = fixture_lines();
        for cut in 1..lines.len() {
            let dir = TempDir::new().unwrap();
            let path = transcript_path(&dir);
            append(&path, &lines[..cut]);
            let first = parse_claude_file_with_checkpoint(&path, None);
            let checkpoint = first
                .checkpoint
                .unwrap_or_else(|| panic!("a complete prefix of {cut} lines checkpoints"));

            append(&path, &lines[cut..]);
            let resumed = resume_claude_file(&path, None, &checkpoint, &first.messages)
                .unwrap_or_else(|| panic!("a transcript grown after line {cut} resumes"));
            let full = parse_claude_file_with_checkpoint(&path, None);

            assert!(full.messages.len() >= 4, "the fixture produces messages");
            assert_eq!(resumed.messages, full.messages, "messages after line {cut}");
            assert_eq!(
                resumed.checkpoint, full.checkpoint,
                "checkpoint after line {cut}"
            );
        }
    }

    #[test]
    fn test_resume_chains_across_appends() {
        let lines = fixture_lines();
        let dir = TempDir::new().unwrap();
        let path = transcript_path(&dir);
        append(&path, &lines[..2]);
        let mut parsed = parse_claude_file_with_checkpoint(&path, None);
        for chunk in [2..6, 6..11, 11..lines.len()] {
            append(&path, &lines[chunk.clone()]);
            let checkpoint = parsed.checkpoint.take().expect("every chunk ends a line");
            parsed = resume_claude_file(&path, None, &checkpoint, &parsed.messages)
                .unwrap_or_else(|| panic!("resume before lines {chunk:?}"));
        }
        let full = parse_claude_file_with_checkpoint(&path, None);
        assert_eq!(parsed.messages, full.messages);
        assert_eq!(parsed.checkpoint, full.checkpoint);
    }

    #[test]
    fn test_resume_refuses_a_rewritten_prefix_a_truncation_and_an_unchanged_file() {
        let lines = fixture_lines();
        let dir = TempDir::new().unwrap();
        let path = transcript_path(&dir);
        append(&path, &lines[..5]);
        let first = parse_claude_file_with_checkpoint(&path, None);
        let checkpoint = first.checkpoint.clone().unwrap();

        // Same size: nothing to continue.
        assert!(resume_claude_file(&path, None, &checkpoint, &first.messages).is_none());

        // Rewritten in place to the same length, then grown.
        let original = std::fs::read(&path).unwrap();
        let rewritten = String::from_utf8(original.clone()).unwrap().replacen(
            "\"output_tokens\":50",
            "\"output_tokens\":60",
            1,
        );
        assert_eq!(rewritten.len(), original.len());
        std::fs::write(&path, rewritten).unwrap();
        append(&path, &lines[5..]);
        assert!(resume_claude_file(&path, None, &checkpoint, &first.messages).is_none());

        // Truncated below the checkpoint.
        std::fs::write(&path, &original[..original.len() / 2]).unwrap();
        assert!(resume_claude_file(&path, None, &checkpoint, &first.messages).is_none());

        // Truncated, then written past the checkpoint again with other bytes.
        std::fs::write(&path, b"").unwrap();
        append(&path, &lines[1..]);
        assert!(std::fs::metadata(&path).unwrap().len() > original.len() as u64);
        assert!(resume_claude_file(&path, None, &checkpoint, &first.messages).is_none());
    }

    #[test]
    fn test_resume_refuses_cached_messages_the_checkpoint_was_not_taken_with() {
        let lines = fixture_lines();
        let dir = TempDir::new().unwrap();
        let path = transcript_path(&dir);
        append(&path, &lines[..5]);
        let first = parse_claude_file_with_checkpoint(&path, None);
        let checkpoint = first.checkpoint.clone().unwrap();
        append(&path, &lines[5..]);
        assert!(resume_claude_file(&path, None, &checkpoint, &first.messages).is_some());

        let mut changed = first.messages.clone();
        changed[0].tokens.output += 1;
        assert!(resume_claude_file(&path, None, &checkpoint, &changed).is_none());

        let shorter = &first.messages[..first.messages.len() - 1];
        assert!(resume_claude_file(&path, None, &checkpoint, shorter).is_none());

        // Retained history after the live messages does not disturb a resume.
        let mut with_retained = first.messages.clone();
        with_retained.push(first.messages[0].clone());
        assert!(resume_claude_file(&path, None, &checkpoint, &with_retained).is_some());
    }

    #[test]
    fn test_resume_refuses_checkpoint_with_corrupted_parser_state() {
        let lines = fixture_lines();
        let dir = TempDir::new().unwrap();
        let path = transcript_path(&dir);
        append(&path, &lines[..5]);
        let first = parse_claude_file_with_checkpoint(&path, None);
        let mut checkpoint = first.checkpoint.clone().unwrap();
        append(&path, &lines[5..]);
        assert!(resume_claude_file(&path, None, &checkpoint, &first.messages).is_some());

        checkpoint.corrupt_state_for_test();
        assert!(
            resume_claude_file(&path, None, &checkpoint, &first.messages).is_none(),
            "a valid-looking parser-state mutation must force a full parse"
        );
    }

    #[test]
    fn test_no_checkpoint_where_the_end_of_the_file_still_decides_the_result() {
        let timed = r#"{"type":"assistant","timestamp":"2026-10-01T10:00:01.000Z","requestId":"req_a","message":{"id":"msg_a","model":"claude-sonnet-4-5","usage":{"input_tokens":3,"output_tokens":1}}}"#;
        let cases: [(&str, String); 5] = [
            ("a last line without its newline", timed.to_string()),
            (
                "a response with no timestamp of its own or of its request",
                r#"{"type":"assistant","requestId":"req_u","message":{"id":"msg_u","model":"claude-sonnet-4-5","usage":{"input_tokens":3,"output_tokens":1}}}"#
                    .to_string()
                    + "\n",
            ),
            (
                "a tool result with no timestamp",
                r#"{"type":"user","message":{"model":"claude-sonnet-4-5","content":[{"type":"tool_result","tool_use_id":"toolu_u","tool_output":{"output":"abc","input_tokens":3}}]}}"#
                    .to_string()
                    + "\n",
            ),
            (
                "a headless stream still open",
                format!(
                    "{timed}\n{}\n",
                    r#"{"type":"message_start","message":{"model":"claude-sonnet-4-5","usage":{"input_tokens":5,"output_tokens":1}}}"#
                ),
            ),
            (
                "a completed headless message",
                format!(
                    "{timed}\n{}\n{}\n",
                    r#"{"type":"message_start","timestamp":"2026-10-01T10:00:02.000Z","message":{"model":"claude-sonnet-4-5","usage":{"input_tokens":5,"output_tokens":1}}}"#,
                    r#"{"type":"message_stop"}"#
                ),
            ),
        ];
        for (case, content) in cases {
            let dir = TempDir::new().unwrap();
            let path = transcript_path(&dir);
            std::fs::write(&path, &content).unwrap();
            let parsed = parse_claude_file_with_checkpoint(&path, None);
            assert!(!parsed.messages.is_empty(), "{case}: the fixture parses");
            assert!(parsed.checkpoint.is_none(), "{case}: no checkpoint");
        }

        // The control: the same response, timed and complete, does checkpoint.
        let dir = TempDir::new().unwrap();
        let path = transcript_path(&dir);
        std::fs::write(&path, format!("{timed}\n")).unwrap();
        assert!(parse_claude_file_with_checkpoint(&path, None)
            .checkpoint
            .is_some());

        // A `.json` transcript can be a headless document, decided by the
        // whole file. Two lines are not one JSON document, so this one is
        // read as JSONL, and still does not checkpoint.
        let json_path = path.with_extension("json");
        let second = timed.replace("msg_a", "msg_b").replace("req_a", "req_b");
        std::fs::write(&json_path, format!("{timed}\n{second}\n")).unwrap();
        let parsed = parse_claude_file_with_checkpoint(&json_path, None);
        assert_eq!(parsed.messages.len(), 2);
        assert!(parsed.checkpoint.is_none());
    }

    #[test]
    fn test_reused_message_digest_buffer_preserves_the_wire_digest() {
        let lines = fixture_lines();
        let dir = TempDir::new().unwrap();
        let path = transcript_path(&dir);
        append(&path, &lines);
        let messages = parse_claude_file_with_checkpoint(&path, None).messages;

        let mut allocating_hasher = Sha256::new();
        for message in &messages {
            let bytes = bincode::serialize(message).unwrap();
            allocating_hasher.update((bytes.len() as u64).to_le_bytes());
            allocating_hasher.update(&bytes);
        }
        let allocating_digest: [u8; 32] = allocating_hasher.finalize().into();
        assert_eq!(claude_message_digest(&messages), Some(allocating_digest));
    }

    #[test]
    fn test_checkpointed_parse_matches_the_plain_parse() {
        let lines = fixture_lines();
        let dir = TempDir::new().unwrap();
        let path = transcript_path(&dir);
        append(&path, &lines);
        let checkpointed = parse_claude_file_with_checkpoint(&path, None);
        let mut parent_cache = ParentSubagentTypeCache::new();
        let plain = parse_claude_file_internal(&path, &mut parent_cache, None, false);
        assert_eq!(checkpointed.messages, plain.messages);
        assert!(checkpointed.checkpoint.is_some());
        assert!(
            plain.checkpoint.is_none(),
            "the plain parser must not construct a discarded checkpoint"
        );
    }
}

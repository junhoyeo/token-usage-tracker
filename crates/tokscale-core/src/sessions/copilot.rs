//! GitHub Copilot OTEL parser
//!
//! Parses file-exported OpenTelemetry JSONL emitted by Copilot CLI and VS Code
//! Copilot Chat monitoring. Chat spans and inference log records are preferred;
//! aggregate agent records are only used as a fallback to avoid double counting.

use super::utils::{file_modified_timestamp_ms, for_each_json_line};
use super::{normalize_workspace_key, workspace_label_from_key, SharedStr, UnifiedMessage};
use crate::provider_identity::inferred_provider_from_model;
use crate::TokenBreakdown;
use serde_json::{Map, Value};
use sha2::Digest;
use std::collections::{HashMap, HashSet};
use std::path::Path;

pub fn parse_copilot_file(path: &Path) -> Vec<UnifiedMessage> {
    let fallback_timestamp = file_modified_timestamp_ms(path);
    let file_scope = file_scope(path);
    // One read over the file (#1209). A usage record does not always carry
    // its own model, session, or agent id — those often arrive on a different
    // line sharing the same trace id, possibly a *later* line — so the trace
    // map must cover the whole file before any usage resolves. The read keeps
    // only small owned fields per line — the map's, plus one compact
    // unresolved candidate per usage record — and drops each JSON value at
    // once; the candidates resolve against the finished map after the read.
    // The previous shape kept every line's full DOM alive for both walks,
    // which on multi-GB Copilot CLI exports cost gigabytes for a map worth
    // megabytes.
    //
    // The map and the usage come from the same bytes on purpose. Copilot CLI
    // appends to the live export while a scan runs, and a parser that
    // reopened the file to emit usage against a map built by an earlier walk
    // emitted a usage record whose context landed after that walk hit EOF as
    // model `unknown` under its trace id — a session id the desktop and VS
    // Code dedup in lib.rs keys on, so a turn those sources also hold can
    // count twice.
    //
    // The index below counts successfully parsed records, not physical
    // lines: the old shape pushed only parseable lines into `records` and
    // enumerated that vector, so the line-index dedup-key fallback must keep
    // counting the same way. A blank or malformed line (which the old shape
    // dropped) must not shift the keys of the records after it.
    let mut contexts: HashMap<String, TraceContext> = HashMap::new();
    let mut fallback = TraceFallbackAccum::default();
    let mut pending: Vec<PendingUsageCandidate> = Vec::new();
    let mut parsed = 0usize;
    for_each_json_line(path, &mut |_, trimmed| {
        if let Ok(record) = serde_json::from_str::<Value>(trimmed) {
            accumulate_trace_context(&mut contexts, &record);
            fallback.accumulate(&record);
            if let Some(candidate) =
                pending_candidate_from_record(&record, parsed, fallback_timestamp)
            {
                pending.push(candidate);
            }
            parsed += 1;
        }
    });
    let trace_contexts = finish_trace_contexts(contexts, fallback);
    let candidates: Vec<CopilotUsageCandidate> = pending
        .into_iter()
        .map(|candidate| candidate.resolve(&trace_contexts, &file_scope))
        .collect();

    let chat_traces = candidate_trace_contexts(&candidates, CopilotUsageSource::ChatSpan);
    let inference_traces = candidate_trace_contexts(&candidates, CopilotUsageSource::InferenceLog);
    let agent_turn_traces = candidate_trace_contexts(&candidates, CopilotUsageSource::AgentTurnLog);
    let chat_response_ids = candidate_response_ids(&candidates, CopilotUsageSource::ChatSpan);
    let inference_response_ids =
        candidate_response_ids(&candidates, CopilotUsageSource::InferenceLog);
    let agent_turn_response_ids =
        candidate_response_ids(&candidates, CopilotUsageSource::AgentTurnLog);

    let emitted_candidates = candidates
        .into_iter()
        .filter(|candidate| {
            should_emit_candidate(
                candidate,
                &chat_traces,
                &inference_traces,
                &agent_turn_traces,
                &chat_response_ids,
                &inference_response_ids,
                &agent_turn_response_ids,
            )
        })
        .collect();

    merge_duplicate_candidates(emitted_candidates)
        .into_iter()
        .map(CopilotUsageCandidate::into_message)
        .collect()
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum CopilotUsageSource {
    ChatSpan,
    InferenceLog,
    AgentTurnLog,
    AgentSummarySpan,
}

struct TraceContext {
    model: Option<String>,
    session_id: Option<String>,
    session_id_priority: SessionIdPriority,
    agent_id: Option<String>,
    workspace: Option<WorkspaceEvidence>,
}

/// Whether an attribution was observed or merely a display fallback. Provider
/// is inferred from model, so it has the model's provenance. Trace enrichment
/// is populated evidence too; it must not override a conflicting record.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
pub enum ContextOrigin {
    Missing,
    Trace,
    Record,
}

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
pub struct CopilotContextProvenance {
    pub model: ContextOrigin,
    pub session: ContextOrigin,
    pub agent: ContextOrigin,
    /// Rank of the evidence behind the row's workspace, so merges across
    /// files keep the strongest workspace with its own label.
    pub workspace: Option<WorkspaceRank>,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CopilotRequestEvidence {
    pub(crate) id: Option<SharedStr>,
    pub(crate) completed_at: Option<i64>,
}

/// How a workspace was identified, weakest first.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
pub enum WorkspaceRank {
    Repository,
    ProjectName,
    Cwd,
}

/// A workspace key and its label, which always travel together.
#[derive(Debug, Clone, PartialEq, Eq)]
struct WorkspaceEvidence {
    key: String,
    label: Option<String>,
    rank: WorkspaceRank,
}

/// The higher-ranked workspace; on equal rank the smaller key, so the result
/// does not depend on the order records or files are read.
fn preferred_workspace(
    current: Option<WorkspaceEvidence>,
    candidate: Option<WorkspaceEvidence>,
) -> Option<WorkspaceEvidence> {
    match (current, candidate) {
        (Some(current), Some(candidate)) => {
            let replace = candidate.rank > current.rank
                || (candidate.rank == current.rank && candidate.key < current.key);
            Some(if replace { candidate } else { current })
        }
        (current, candidate) => current.or(candidate),
    }
}

struct CopilotUsageCandidate {
    source: CopilotUsageSource,
    trace_id: Option<String>,
    response_id: Option<String>,
    request_id: Option<SharedStr>,
    model: String,
    provider_id: String,
    session_id: String,
    workspace: Option<WorkspaceEvidence>,
    timestamp_ms: i64,
    duration_ms: Option<i64>,
    start_timestamp_ms: Option<i64>,
    end_timestamp_ms: Option<i64>,
    cache_hit_rate_incomplete: bool,
    tokens: TokenBreakdown,
    dedup_key: String,
    agent: Option<String>,
    agent_is_direct: bool,
    context: CopilotContextProvenance,
}

/// A usage record as read off the file, with everything that depends on the
/// trace map still unresolved. The map is complete only once the whole file
/// has been read, so each usage record waits here as a handful of small
/// owned fields — not its JSON value — until [`PendingUsageCandidate::resolve`]
/// turns it into a [`CopilotUsageCandidate`].
struct PendingUsageCandidate {
    source: CopilotUsageSource,
    trace_id: Option<String>,
    span_id: Option<String>,
    response_id: Option<String>,
    request_id: Option<SharedStr>,
    /// The record's own model attribute; the trace's model fills in when
    /// absent.
    model: Option<String>,
    /// The record's own session attribute; the trace's session, then the
    /// trace id, fill in when absent.
    session_id: Option<String>,
    /// The record's own turn index, part of the agent-turn dedup key.
    turn_index: Option<i64>,
    timestamp_ms: i64,
    duration_ms: Option<i64>,
    start_timestamp_ms: Option<i64>,
    end_timestamp_ms: Option<i64>,
    cache_hit_rate_incomplete: bool,
    tokens: TokenBreakdown,
    /// Position among successfully parsed records, the dedup-key fallback for
    /// a record with no stable identity of its own.
    index: usize,
    /// The record's own `gen_ai.agent.id`.
    agent: Option<String>,
    /// The workspace named by the record itself, including its resource.
    workspace: Option<WorkspaceEvidence>,
}

impl PendingUsageCandidate {
    fn resolve(
        self,
        trace_contexts: &HashMap<String, TraceContext>,
        file_scope: &str,
    ) -> CopilotUsageCandidate {
        let trace_context = self
            .trace_id
            .as_deref()
            .and_then(|trace_id| trace_contexts.get(trace_id));

        let origin = |direct: bool, inherited: bool| {
            if direct {
                ContextOrigin::Record
            } else if inherited {
                ContextOrigin::Trace
            } else {
                ContextOrigin::Missing
            }
        };
        let context = CopilotContextProvenance {
            model: origin(
                self.model.is_some(),
                trace_context.is_some_and(|c| c.model.is_some()),
            ),
            session: origin(
                self.session_id.is_some(),
                trace_context.is_some_and(|c| c.session_id.is_some()),
            ),
            agent: origin(
                self.agent.is_some(),
                trace_context.is_some_and(|c| c.agent_id.is_some()),
            ),
            workspace: None,
        };
        let model = self
            .model
            .or_else(|| trace_context.and_then(|context| context.model.clone()))
            .unwrap_or_else(|| "unknown".to_string());
        let provider_id = inferred_provider_from_model(&model)
            .unwrap_or("github-copilot")
            .to_string();
        let session_id = self
            .session_id
            .or_else(|| trace_context.and_then(|context| context.session_id.clone()))
            .or_else(|| self.trace_id.clone())
            .unwrap_or_else(|| "unknown-session".to_string());
        let dedup_key = dedup_key(
            self.source,
            self.trace_id.as_deref(),
            self.span_id.as_deref(),
            self.turn_index,
            &session_id,
            self.timestamp_ms,
            self.index,
        );
        // A span is globally identified by its trace ID AND span ID. Bare
        // span IDs and line ordinals are only stable within this source file;
        // equal sparse identities in different exports may be separate calls.
        let globally_stable = match self.source {
            CopilotUsageSource::ChatSpan
            | CopilotUsageSource::AgentSummarySpan
            | CopilotUsageSource::InferenceLog => self.trace_id.is_some() && self.span_id.is_some(),
            CopilotUsageSource::AgentTurnLog => {
                self.trace_id.is_some() && self.turn_index.is_some()
            }
        };
        let dedup_key = if globally_stable {
            dedup_key
        } else {
            format!("file:{file_scope}:{dedup_key}")
        };
        // Per-record attribution first: when a chat/inference record carries its
        // own gen_ai.agent.id (e.g. a sub-agent turn inside a shared trace), use
        // it so sub-agents are not mis-attributed to the trace's first agent.
        // Fall back to the trace-level agent (typically from the invoke_agent
        // span) only when the record itself has none.
        let agent_is_direct = self.agent.is_some();
        let agent = self
            .agent
            .or_else(|| trace_context.and_then(|context| context.agent_id.clone()));

        // A record's own workspace wins unless its trace names a stronger one.
        let trace_workspace = trace_context
            .and_then(|context| context.workspace.clone())
            .filter(|trace| {
                self.workspace
                    .as_ref()
                    .is_none_or(|direct| trace.rank > direct.rank)
            });
        let workspace = trace_workspace.or(self.workspace);
        CopilotUsageCandidate {
            source: self.source,
            trace_id: self.trace_id,
            response_id: self.response_id,
            request_id: self.request_id,
            model,
            provider_id,
            session_id,
            workspace,
            timestamp_ms: self.timestamp_ms,
            duration_ms: self.duration_ms,
            start_timestamp_ms: self.start_timestamp_ms,
            end_timestamp_ms: self.end_timestamp_ms,
            cache_hit_rate_incomplete: self.cache_hit_rate_incomplete,
            tokens: self.tokens,
            dedup_key,
            agent,
            agent_is_direct,
            context,
        }
    }
}

#[derive(Clone, Copy, Eq, Ord, PartialEq, PartialOrd)]
enum SessionIdPriority {
    Missing,
    Response,
    Interaction,
    Session,
}

impl CopilotUsageCandidate {
    fn into_message(self) -> UnifiedMessage {
        let mut message = UnifiedMessage::new_with_dedup(
            "copilot",
            self.model,
            self.provider_id,
            self.session_id,
            self.timestamp_ms,
            self.tokens,
            0.0,
            Some(self.dedup_key),
        );
        message.duration_ms = self.duration_ms;
        message.agent = self.agent.map(crate::sessions::SharedStr::from);
        let mut context = self.context;
        if let Some(workspace) = self.workspace {
            context.workspace = Some(workspace.rank);
            message.set_workspace(Some(workspace.key), workspace.label);
        }
        message.copilot_context = Some(context);
        if matches!(
            self.source,
            CopilotUsageSource::ChatSpan | CopilotUsageSource::InferenceLog
        ) {
            message.copilot_request = Some(CopilotRequestEvidence {
                id: self.request_id,
                completed_at: match self.source {
                    CopilotUsageSource::InferenceLog => {
                        self.end_timestamp_ms.or(self.start_timestamp_ms)
                    }
                    _ => self.end_timestamp_ms,
                },
            });
        }
        message.cache_hit_rate_incomplete = self.cache_hit_rate_incomplete;
        message
    }

    fn merge_duplicate(&mut self, duplicate: Self) {
        (self.tokens, self.cache_hit_rate_incomplete) = merge_snapshot_tokens(
            &self.tokens,
            self.cache_hit_rate_incomplete,
            &duplicate.tokens,
            duplicate.cache_hit_rate_incomplete,
        );

        let fallback_timestamp_ms = self.timestamp_ms.min(duplicate.timestamp_ms);
        let fallback_duration_ms = self.duration_ms.max(duplicate.duration_ms);
        self.start_timestamp_ms = match (self.start_timestamp_ms, duplicate.start_timestamp_ms) {
            (Some(current), Some(candidate)) => Some(current.min(candidate)),
            (current, candidate) => current.or(candidate),
        };
        self.end_timestamp_ms = self.end_timestamp_ms.max(duplicate.end_timestamp_ms);
        self.request_id = preferred_request_id(self.request_id.take(), duplicate.request_id);
        self.timestamp_ms = self.start_timestamp_ms.unwrap_or(fallback_timestamp_ms);
        self.duration_ms = self
            .start_timestamp_ms
            .zip(self.end_timestamp_ms)
            .and_then(|(start_timestamp_ms, end_timestamp_ms)| {
                let duration_ms = end_timestamp_ms.saturating_sub(start_timestamp_ms);
                (duration_ms > 0).then_some(duration_ms)
            })
            .max(fallback_duration_ms);

        let duplicate_agent = duplicate.agent.filter(|agent| !agent.is_empty());
        // Direct attribution outranks fallback; equal-authority conflicts use a
        // stable lexical tie-break so duplicate merging is order-independent.
        let replace_agent = match (
            self.agent.as_deref().filter(|agent| !agent.is_empty()),
            duplicate_agent.as_deref(),
        ) {
            (None, Some(_)) => true,
            (Some(_), Some(_)) if self.agent_is_direct != duplicate.agent_is_direct => {
                duplicate.agent_is_direct
            }
            (Some(current), Some(candidate)) => candidate < current,
            _ => false,
        };
        if replace_agent {
            self.agent = duplicate_agent;
            self.agent_is_direct = duplicate.agent_is_direct;
            self.context.agent = duplicate.context.agent;
        }

        self.workspace = preferred_workspace(self.workspace.take(), duplicate.workspace);
    }
}

/// Complete the trace map once the whole file has been read. The per-line
/// half — [`accumulate_trace_context`] and [`TraceFallbackAccum::accumulate`]
/// — copies only the small owned fields the map needs out of each line, so
/// the line's JSON value can be dropped before reading the next. Peak cost is
/// the map — one small entry per trace — not the file.
fn finish_trace_contexts(
    mut contexts: HashMap<String, TraceContext>,
    fallback: TraceFallbackAccum,
) -> HashMap<String, TraceContext> {
    // Trace-level agent is only a FALLBACK for records that carry no
    // gen_ai.agent.id of their own (see candidate_from_attributes). Prefer the
    // ROOT invoke_agent span's agent id — the invoke_agent span whose parent
    // chain contains no other invoke_agent span — so a nested task/sub-agent
    // invoke inside the main invocation does not become the trace default.
    // This is resolved in a dedicated step because OTel export order is not
    // guaranteed: the root invoke_agent span may export after a nested one (or
    // after the chat spans it should cover), so the whole span hierarchy must
    // be known before the root can be picked. Per-record agent ids still take
    // precedence at attribution time.
    for (trace_id, agent_id) in fallback.resolve() {
        if let Some(context) = contexts.get_mut(&trace_id) {
            context.agent_id = Some(agent_id);
        }
    }

    contexts
}

fn accumulate_trace_context(contexts: &mut HashMap<String, TraceContext>, record: &Value) {
    let Some(trace_id) = trace_id_from_record(record) else {
        return;
    };

    let Some(attributes) = record.get("attributes").and_then(Value::as_object) else {
        return;
    };

    let context = contexts
        .entry(trace_id.to_string())
        .or_insert(TraceContext {
            model: None,
            session_id: None,
            session_id_priority: SessionIdPriority::Missing,
            agent_id: None,
            workspace: None,
        });

    if context.model.is_none() {
        context.model = first_non_empty_attr(attributes, MODEL_ATTRS).map(str::to_string);
    }

    if let Some((session_id, priority)) = best_session_attr(attributes) {
        if priority > context.session_id_priority {
            context.session_id = Some(session_id.to_string());
            context.session_id_priority = priority;
        }
    }

    if let Some(workspace) = workspace_from_record(record, attributes) {
        context.workspace = preferred_workspace(context.workspace.take(), Some(workspace));
    }
}

/// Intermediate trace-fallback state accumulated line by line in
/// [`parse_copilot_file`], then resolved once the whole file has been seen.
///
/// The fallback prefers the ROOT invoke_agent span (see
/// [`finish_trace_contexts`]), which export order cannot be relied on to
/// surface first — the root invoke_agent span may export after a nested one,
/// or after the chat spans it should cover — so the span hierarchy must be
/// complete before the root can be picked. That is the other half of why
/// usage waits for the end of the file: the decision needs lines that may
/// come later than the usage they explain. All keys are owned: the read
/// drops each line's JSON value before reading the next, so nothing here may
/// borrow from a record.
#[derive(Default)]
struct TraceFallbackAccum {
    /// `(trace_id, span_id) -> parent_span_id`: OTel structure, collected
    /// before the attributes gate so attribute-less intermediary spans still
    /// link nested invokes back to the root.
    parent_of: HashMap<(String, String), String>,
    /// Span ids of every invoke_agent span, used to detect a nested invoke.
    /// Span ids are unique only within a trace, so the identity is scoped by
    /// both ids.
    invoke_agent_span_ids: HashSet<(String, String)>,
    /// Per trace: invoke_agent spans in input order, each with its agent id.
    trace_invoke_agents: HashMap<String, Vec<(String, Option<String>)>>,
    /// Per trace: first non-empty agent id seen on any record (ultimate
    /// fallback for traces whose invoke_agent spans name no agent, or that
    /// have none).
    trace_first_agent: HashMap<String, String>,
}

impl TraceFallbackAccum {
    fn accumulate(&mut self, record: &Value) {
        let Some(trace_id) = trace_id_from_record(record) else {
            return;
        };

        if let (Some(span_id), Some(parent_span_id)) = (
            span_id_from_record(record),
            parent_span_id_from_record(record),
        ) {
            self.parent_of.insert(
                (trace_id.to_string(), span_id.to_string()),
                parent_span_id.to_string(),
            );
        }

        let Some(attributes) = record.get("attributes").and_then(Value::as_object) else {
            return;
        };

        let agent_id = first_non_empty_attr(attributes, &["gen_ai.agent.id"]);

        if is_agent_summary_span_record(record, attributes) {
            if let Some(span_id) = span_id_from_record(record) {
                self.invoke_agent_span_ids
                    .insert((trace_id.to_string(), span_id.to_string()));
                self.trace_invoke_agents
                    .entry(trace_id.to_string())
                    .or_default()
                    .push((span_id.to_string(), agent_id.map(str::to_string)));
            }
        }

        if let Some(agent_id) = agent_id {
            self.trace_first_agent
                .entry(trace_id.to_string())
                .or_insert_with(|| agent_id.to_string());
        }
    }

    /// Resolve the trace-level fallback agent id for each trace, preferring
    /// the ROOT invoke_agent span (the invoke_agent span whose parent chain
    /// contains no other invoke_agent span). A trace can hold several
    /// invoke_agent spans when a task/sub-agent is invoked inside the main
    /// agent invocation; the sub-agent's invoke_agent is nested and must not
    /// become the trace default. When a trace has no invoke_agent span, fall
    /// back to the first non-empty gen_ai.agent.id seen in the trace (input
    /// order).
    fn resolve(self) -> HashMap<String, String> {
        let mut fallback = HashMap::new();

        for (trace_id, invokes) in &self.trace_invoke_agents {
            // Prefer the first ROOT invoke_agent span that carries an agent id.
            // Fall back to any invoke_agent span with an agent id when no root does
            // (e.g. only a nested invoke names an agent) so the trace still
            // resolves to an invoke_agent default rather than a bare chat span.
            let resolved = invokes
                .iter()
                .filter(|(span_id, _)| {
                    is_root_invoke_agent(
                        trace_id,
                        span_id,
                        &self.parent_of,
                        &self.invoke_agent_span_ids,
                    )
                })
                .find_map(|(_, agent_id)| agent_id.as_deref())
                .or_else(|| invokes.iter().find_map(|(_, agent_id)| agent_id.as_deref()));
            if let Some(agent_id) = resolved {
                fallback.insert(trace_id.clone(), agent_id.to_string());
            }
        }

        // Traces without any invoke_agent span (or whose invoke_agent spans name no
        // agent) keep the first non-empty agent id seen in the trace.
        for (trace_id, agent_id) in self.trace_first_agent {
            fallback.entry(trace_id).or_insert(agent_id);
        }

        fallback
    }
}

/// An invoke_agent span is a ROOT when no span in its parent chain is itself an
/// invoke_agent span. Nested task/sub-agent invokes therefore resolve to false.
fn is_root_invoke_agent(
    trace_id: &str,
    span_id: &str,
    parent_of: &HashMap<(String, String), String>,
    invoke_agent_span_ids: &HashSet<(String, String)>,
) -> bool {
    // One key allocation per chain step; the walk runs once per invoke_agent
    // span (trace scale, not record scale), so clarity wins over interning.
    let mut current = parent_of
        .get(&(trace_id.to_owned(), span_id.to_owned()))
        .map(String::as_str);
    let mut visited: HashSet<(String, String)> = HashSet::new();
    while let Some(parent) = current {
        if invoke_agent_span_ids.contains(&(trace_id.to_owned(), parent.to_owned())) {
            return false;
        }
        if !visited.insert((trace_id.to_owned(), parent.to_owned())) {
            // Guard against malformed/cyclic parent references.
            break;
        }
        current = parent_of
            .get(&(trace_id.to_owned(), parent.to_owned()))
            .map(String::as_str);
    }
    true
}

fn pending_candidate_from_record(
    record: &Value,
    index: usize,
    fallback_timestamp: i64,
) -> Option<PendingUsageCandidate> {
    let attributes = record.get("attributes").and_then(Value::as_object)?;
    let trace_id = trace_id_from_record(record).map(str::to_string);

    if is_chat_span_record(record, attributes) {
        return candidate_from_attributes(
            CopilotUsageSource::ChatSpan,
            record,
            attributes,
            trace_id,
            index,
            fallback_timestamp,
        );
    }

    if is_inference_log_record(record, attributes) {
        return candidate_from_attributes(
            CopilotUsageSource::InferenceLog,
            record,
            attributes,
            trace_id,
            index,
            fallback_timestamp,
        );
    }

    if is_agent_turn_log_record(record, attributes) {
        return candidate_from_attributes(
            CopilotUsageSource::AgentTurnLog,
            record,
            attributes,
            trace_id,
            index,
            fallback_timestamp,
        );
    }

    if is_agent_summary_span_record(record, attributes) {
        return candidate_from_attributes(
            CopilotUsageSource::AgentSummarySpan,
            record,
            attributes,
            trace_id,
            index,
            fallback_timestamp,
        );
    }

    None
}

fn candidate_from_attributes(
    source: CopilotUsageSource,
    record: &Value,
    attributes: &Map<String, Value>,
    trace_id: Option<String>,
    index: usize,
    fallback_timestamp: i64,
) -> Option<PendingUsageCandidate> {
    let reported_input = attributes
        .get("gen_ai.usage.input_tokens")
        .and_then(value_as_i64)
        .filter(|value| *value >= 0);
    let input = reported_input.unwrap_or(0);
    let output = attr_i64_first(attributes, &["gen_ai.usage.output_tokens"]);
    let cache_read_keys = [
        "gen_ai.usage.cache_read.input_tokens",
        "gen_ai.usage.cache_read_input_tokens",
    ];
    let cache_read = attr_i64_first(attributes, &cache_read_keys);
    let has_cache_read = cache_read > 0
        || cache_read_keys
            .iter()
            .any(|key| attributes.get(*key).and_then(value_as_i64) == Some(0));
    let cache_write = attr_i64_first(
        attributes,
        &[
            "gen_ai.usage.cache_write.input_tokens",
            "gen_ai.usage.cache_creation.input_tokens",
            "gen_ai.usage.cache_write_input_tokens",
            "gen_ai.usage.cache_creation_input_tokens",
        ],
    );
    let reasoning = attr_i64_first(
        attributes,
        &[
            "gen_ai.usage.reasoning.output_tokens",
            "gen_ai.usage.reasoning_tokens",
        ],
    );

    let tokens = normalize_input_tokens(input, output, cache_read, cache_write, reasoning);
    if tokens.total() == 0 {
        return None;
    }

    let response_id = attributes
        .get("gen_ai.response.id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string);
    let request_id = first_non_empty_attr(attributes, &["github.copilot.service_request_id"])
        .map(SharedStr::from);

    let model = first_non_empty_attr(attributes, MODEL_ATTRS).map(str::to_string);
    let session_id = best_session_attr(attributes).map(|(session_id, _)| session_id.to_string());
    let record_timestamp_ms = timestamp_ms_from_record(record);
    let timestamp_ms = record_timestamp_ms.unwrap_or(fallback_timestamp);
    let duration_ms = duration_ms_from_record(record);
    // Preserve explicit interval boundaries separately: an end-only exporter
    // update uses endTime as its timestamp but must not treat that end as a start.
    let explicit_start_ms = record.get("startTime").and_then(timestamp_ms_from_value);
    let explicit_end_ms = record.get("endTime").and_then(timestamp_ms_from_value);
    let start_timestamp_ms = explicit_start_ms.or_else(|| {
        record_timestamp_ms.filter(|_| duration_ms.is_some() || explicit_end_ms.is_none())
    });
    let end_timestamp_ms = explicit_end_ms.or_else(|| {
        record_timestamp_ms
            .zip(duration_ms)
            .map(|(start, duration)| start.saturating_add(duration))
    });
    let span_id = span_id_from_record(record).map(str::to_string);
    let turn_index = ["turn.index", "copilot_chat.turn.index"]
        .iter()
        .find_map(|key| attributes.get(*key).and_then(value_as_i64));
    let agent = first_non_empty_attr(attributes, &["gen_ai.agent.id"]).map(str::to_string);
    let workspace = workspace_from_record(record, attributes);

    Some(PendingUsageCandidate {
        source,
        trace_id,
        span_id,
        response_id,
        request_id,
        model,
        session_id,
        turn_index,
        timestamp_ms,
        duration_ms,
        start_timestamp_ms,
        end_timestamp_ms,
        cache_hit_rate_incomplete: reported_input.is_none()
            || !has_cache_read
            || cache_read > input,
        tokens,
        index,
        agent,
        workspace,
    })
}

fn candidate_trace_contexts(
    candidates: &[CopilotUsageCandidate],
    source: CopilotUsageSource,
) -> HashSet<String> {
    candidates
        .iter()
        .filter(|candidate| candidate.source == source)
        .filter_map(|candidate| candidate.trace_id.clone())
        .collect()
}

fn candidate_response_ids(
    candidates: &[CopilotUsageCandidate],
    source: CopilotUsageSource,
) -> HashSet<String> {
    candidates
        .iter()
        .filter(|candidate| candidate.source == source)
        .filter_map(|candidate| candidate.response_id.clone())
        .collect()
}

fn should_emit_candidate(
    candidate: &CopilotUsageCandidate,
    chat_traces: &HashSet<String>,
    inference_traces: &HashSet<String>,
    agent_turn_traces: &HashSet<String>,
    chat_response_ids: &HashSet<String>,
    inference_response_ids: &HashSet<String>,
    agent_turn_response_ids: &HashSet<String>,
) -> bool {
    // Cross-source priority filtering keys off two stable per-event identifiers:
    // the OTel `trace_id` and `gen_ai.response.id`. Either match is sufficient
    // to suppress a lower-priority lane, which closes the mixed-trace gap where
    // one record carries a trace_id and another (describing the same response)
    // does not. Coarse session attributes such as gen_ai.conversation.id span
    // multiple turns and are intentionally NOT used here.
    let trace_id = candidate.trace_id.as_deref();
    let response_id = candidate.response_id.as_deref();

    let trace_match = |traces: &HashSet<String>| trace_id.is_some_and(|id| traces.contains(id));
    let response_match =
        |response_ids: &HashSet<String>| response_id.is_some_and(|id| response_ids.contains(id));

    match candidate.source {
        CopilotUsageSource::ChatSpan => true,
        CopilotUsageSource::InferenceLog => {
            !trace_match(chat_traces) && !response_match(chat_response_ids)
        }
        CopilotUsageSource::AgentTurnLog => {
            !trace_match(chat_traces)
                && !trace_match(inference_traces)
                && !response_match(chat_response_ids)
                && !response_match(inference_response_ids)
        }
        CopilotUsageSource::AgentSummarySpan => {
            !trace_match(chat_traces)
                && !trace_match(inference_traces)
                && !trace_match(agent_turn_traces)
                && !response_match(chat_response_ids)
                && !response_match(inference_response_ids)
                && !response_match(agent_turn_response_ids)
        }
    }
}

fn merge_duplicate_candidates(
    candidates: Vec<CopilotUsageCandidate>,
) -> Vec<CopilotUsageCandidate> {
    let mut merged: Vec<CopilotUsageCandidate> = Vec::with_capacity(candidates.len());
    let mut indexes: HashMap<String, usize> = HashMap::with_capacity(candidates.len());

    for candidate in candidates {
        if let Some(index) = indexes.get(&candidate.dedup_key).copied() {
            merged[index].merge_duplicate(candidate);
        } else {
            indexes.insert(candidate.dedup_key.clone(), merged.len());
            merged.push(candidate);
        }
    }

    merged
}

const MODEL_ATTRS: &[&str] = &["gen_ai.response.model", "gen_ai.request.model"];
const SESSION_ATTRS: &[(&str, SessionIdPriority)] = &[
    ("gen_ai.conversation.id", SessionIdPriority::Session),
    ("copilot_chat.session_id", SessionIdPriority::Session),
    ("copilot_chat.chat_session_id", SessionIdPriority::Session),
    ("session.id", SessionIdPriority::Session),
    (
        "github.copilot.interaction_id",
        SessionIdPriority::Interaction,
    ),
    ("gen_ai.response.id", SessionIdPriority::Response),
];

fn is_chat_span_record(value: &Value, attributes: &Map<String, Value>) -> bool {
    if !is_span_record(value) {
        return false;
    }

    if attr_str(attributes, "gen_ai.operation.name") == Some("chat") {
        return true;
    }

    value
        .get("name")
        .and_then(Value::as_str)
        .is_some_and(|name| name.starts_with("chat "))
}

fn is_agent_summary_span_record(value: &Value, attributes: &Map<String, Value>) -> bool {
    if !is_span_record(value) {
        return false;
    }

    if attr_str(attributes, "gen_ai.operation.name") == Some("invoke_agent") {
        return true;
    }

    value
        .get("name")
        .and_then(Value::as_str)
        .is_some_and(|name| name.starts_with("invoke_agent "))
}

fn is_inference_log_record(value: &Value, attributes: &Map<String, Value>) -> bool {
    if is_span_record(value) {
        return false;
    }

    attr_str(attributes, "event.name") == Some("gen_ai.client.inference.operation.details")
        || record_body(value).is_some_and(|body| body.starts_with("GenAI inference:"))
}

fn is_agent_turn_log_record(value: &Value, attributes: &Map<String, Value>) -> bool {
    if is_span_record(value) {
        return false;
    }

    attr_str(attributes, "event.name") == Some("copilot_chat.agent.turn")
        || record_body(value).is_some_and(|body| body.starts_with("copilot_chat.agent.turn"))
}

fn is_span_record(value: &Value) -> bool {
    // VS Code Copilot Chat exports omit `type: "span"`, so when `type` is absent
    // we infer span-ness from a top-level `name` plus span identity (spanId or
    // traceId), span timing, or `kind`. This is intentionally permissive for
    // VS Code support. Inference-log and agent-turn-log records do NOT carry a
    // top-level `name` field — that is the property that disambiguates them
    // here. If a future record shape adds a top-level `name`, revisit this.
    match value.get("type").and_then(Value::as_str) {
        Some("span") => return true,
        Some(_) => return false,
        None => {}
    }

    let has_name = value.get("name").and_then(Value::as_str).is_some();
    let has_span_identity = value.get("spanId").and_then(Value::as_str).is_some()
        || value.get("traceId").and_then(Value::as_str).is_some();
    let has_span_timing = value.get("startTime").is_some()
        || value.get("endTime").is_some()
        || value.get("duration").is_some();

    has_name && (has_span_identity || has_span_timing || value.get("kind").is_some())
}

// A W3C Trace Context id (trace or span) is INVALID when it is all-zero hex
// (32 zero chars for a trace id, 16 for a span id) — the sentinel a
// non-recording span context carries. Empty behaves the same way. Records
// without a recording span context carry these sentinel ids, so treat both
// as absent rather than as a real (and, worse, shared-with-other-records)
// identity.
fn is_valid_span_identity_id(id: &str) -> bool {
    !id.is_empty() && !id.chars().all(|c| c == '0')
}

const CWD_ATTRS: &[&str] = &[
    "cwd",
    "process.cwd",
    "process.working_directory",
    "working_directory",
];
const PROJECT_NAME_ATTRS: &[&str] = &[
    "project.name",
    "workspace.name",
    "github.copilot.project.name",
    "github.copilot.workspace.name",
];
const REPOSITORY_ATTRS: &[&str] = &[
    "copilot_chat.repo.remote_url",
    "github.copilot.git.repository",
    "vcs.repository.url",
    "git.repository",
];

/// The strongest workspace a record names in its resource attributes, raw
/// resource attributes, or own attributes. Values are taken only from the
/// record; log paths are never resolved against this machine's filesystem.
fn workspace_from_record(
    record: &Value,
    attributes: &Map<String, Value>,
) -> Option<WorkspaceEvidence> {
    let resource = record
        .pointer("/resource/attributes")
        .and_then(Value::as_object);
    let raw_resource = record
        .pointer("/resource/_rawAttributes")
        .and_then(Value::as_array);
    let first = |keys: &[&str]| -> Option<String> {
        keys.iter()
            .find_map(|key| {
                resource
                    .and_then(|attrs| attrs.get(*key))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
            })
            .or_else(|| {
                keys.iter()
                    .find_map(|key| raw_resource.and_then(|pairs| raw_attribute(pairs, key)))
            })
            .or_else(|| first_non_empty_attr(attributes, keys))
            .map(str::to_string)
    };

    if let Some(key) = first(CWD_ATTRS).and_then(|cwd| normalize_workspace_key(&cwd)) {
        return Some(WorkspaceEvidence {
            label: workspace_label_from_key(&key),
            key,
            rank: WorkspaceRank::Cwd,
        });
    }

    if let Some(name) = first(PROJECT_NAME_ATTRS) {
        let name = name.trim_matches(['/', '\\']).trim();
        if !name.is_empty() {
            return Some(WorkspaceEvidence {
                key: name.to_string(),
                label: Some(name.to_string()),
                rank: WorkspaceRank::ProjectName,
            });
        }
    }

    let (key, label) = first(REPOSITORY_ATTRS).and_then(|url| repository_identity(&url))?;
    Some(WorkspaceEvidence {
        key,
        label: Some(label),
        rank: WorkspaceRank::Repository,
    })
}

/// A non-empty value from an SDK resource's `[[key, value], ...]` pairs.
fn raw_attribute<'a>(pairs: &'a [Value], key: &str) -> Option<&'a str> {
    pairs
        .iter()
        .filter_map(Value::as_array)
        .filter(|pair| pair.first().and_then(Value::as_str) == Some(key))
        .filter_map(|pair| pair.get(1).and_then(Value::as_str))
        .map(str::trim)
        .find(|value| !value.is_empty())
}

/// `host/owner/repo` and `repo` from a git remote URL or scp-style address.
/// User info, port, query and fragment are dropped so credentials embedded in
/// a remote never become part of the key or label.
fn repository_identity(url: &str) -> Option<(String, String)> {
    let url = url.trim();
    let url = url.split(['?', '#']).next().unwrap_or_default();
    let (authority, path) = match url.split_once("://") {
        Some((_, rest)) => rest.split_once('/').unwrap_or((rest, "")),
        // scp form: [user@]host:owner/repo
        None => match url.split_once(':') {
            Some((host, path)) if !host.contains('/') => (host, path),
            _ => ("", url),
        },
    };
    let host = authority.rsplit('@').next().unwrap_or_default();
    let host = host.split(':').next().unwrap_or_default().trim();
    let path = path.trim_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path).trim_matches('/');
    let repo = path.rsplit('/').next().filter(|repo| !repo.is_empty())?;
    let key = if host.is_empty() {
        path.to_string()
    } else {
        format!("{}/{path}", host.to_ascii_lowercase())
    };
    Some((key, repo.to_string()))
}

fn trace_id_from_record(value: &Value) -> Option<&str> {
    // Filter each candidate individually: a zero/empty top-level sentinel must
    // fall through to a valid nested `spanContext` id instead of masking it.
    value
        .get("traceId")
        .and_then(Value::as_str)
        .filter(|trace_id| is_valid_span_identity_id(trace_id))
        .or_else(|| {
            value
                .get("spanContext")
                .and_then(Value::as_object)
                .and_then(|context| context.get("traceId"))
                .and_then(Value::as_str)
                .filter(|trace_id| is_valid_span_identity_id(trace_id))
        })
}

fn span_id_from_record(value: &Value) -> Option<&str> {
    value
        .get("spanId")
        .and_then(Value::as_str)
        .filter(|span_id| is_valid_span_identity_id(span_id))
        .or_else(|| {
            value
                .get("spanContext")
                .and_then(Value::as_object)
                .and_then(|context| context.get("spanId"))
                .and_then(Value::as_str)
                .filter(|span_id| is_valid_span_identity_id(span_id))
        })
}

fn parent_span_id_from_record(value: &Value) -> Option<&str> {
    // OTel exporters may emit an empty, absent, or all-zero parent for a root
    // span; treat those as "no parent" so they never match a real span id —
    // filtering each candidate so a top-level sentinel can't mask a valid
    // nested `spanContext` value.
    value
        .get("parentSpanId")
        .and_then(Value::as_str)
        .filter(|parent_span_id| is_valid_span_identity_id(parent_span_id))
        .or_else(|| {
            value
                .get("spanContext")
                .and_then(Value::as_object)
                .and_then(|context| context.get("parentSpanId"))
                .and_then(Value::as_str)
                .filter(|parent_span_id| is_valid_span_identity_id(parent_span_id))
        })
}

fn file_scope(path: &Path) -> String {
    format!(
        "{:x}",
        sha2::Sha256::digest(path.as_os_str().as_encoded_bytes())
    )
}

fn context_present(message: &UnifiedMessage) -> (bool, bool, bool) {
    message.copilot_context.map_or((true, true, true), |c| {
        (
            c.model != ContextOrigin::Missing,
            c.session != ContextOrigin::Missing,
            c.agent != ContextOrigin::Missing,
        )
    })
}

fn compatible_context(a: &UnifiedMessage, b: &UnifiedMessage) -> bool {
    let (am, as_, aa) = context_present(a);
    let (bm, bs, ba) = context_present(b);
    (!am || !bm || (a.model_id == b.model_id && a.provider_id == b.provider_id))
        && (!as_ || !bs || a.session_id == b.session_id)
        && (!aa || !ba || a.agent == b.agent)
        && a.timestamp == b.timestamp
}

fn same_context(a: &UnifiedMessage, b: &UnifiedMessage) -> bool {
    context_present(a) == context_present(b)
        && a.model_id == b.model_id
        && a.provider_id == b.provider_id
        && a.session_id == b.session_id
        && a.agent == b.agent
        && a.timestamp == b.timestamp
}

/// Missing fields are wildcards, not evidence that two conflicting owners
/// are the same request. Determine ambiguity from the original snapshots,
/// before any enrichment can conceal one of those possible owners.
fn ambiguous_contexts(messages: &[UnifiedMessage]) -> Vec<bool> {
    let mut groups: HashMap<&str, Vec<usize>> = HashMap::new();
    for (index, message) in messages.iter().enumerate() {
        if let Some(key) = message.dedup_key.as_deref() {
            groups.entry(key).or_default().push(index);
        }
    }
    let mut ambiguous = vec![false; messages.len()];
    for indices in groups.values().filter(|indices| indices.len() > 1) {
        for &index in indices {
            let mut models = HashSet::new();
            let mut sessions = HashSet::new();
            let mut agents = HashSet::new();
            for &other in indices {
                let candidate = &messages[other];
                if !compatible_context(&messages[index], candidate) {
                    continue;
                }
                let (model, session, agent) = context_present(candidate);
                if model {
                    models.insert((&candidate.model_id, &candidate.provider_id));
                }
                if session {
                    sessions.insert(&candidate.session_id);
                }
                if agent {
                    agents.insert(&candidate.agent);
                }
                if models.len() > 1 || sessions.len() > 1 || agents.len() > 1 {
                    ambiguous[index] = true;
                    break;
                }
            }
        }
    }
    ambiguous
}

fn enrich_context(existing: &mut UnifiedMessage, other: &UnifiedMessage) {
    let (model, session, agent) = context_present(existing);
    let (other_model, other_session, other_agent) = context_present(other);
    if !model && other_model {
        existing.model_id.clone_from(&other.model_id);
        existing.provider_id.clone_from(&other.provider_id);
    }
    if !session && other_session {
        existing.session_id.clone_from(&other.session_id);
    }
    if !agent && other_agent {
        existing.agent.clone_from(&other.agent);
    }
    if let Some(context) = &mut existing.copilot_context {
        // Unknown provenance is conservatively populated. Never turn an
        // adopted legacy value back into a wildcard on a subsequent merge.
        let other = other.copilot_context.unwrap_or(CopilotContextProvenance {
            model: ContextOrigin::Record,
            session: ContextOrigin::Record,
            agent: ContextOrigin::Record,
            workspace: None,
        });
        context.model = context.model.max(other.model);
        context.session = context.session.max(other.session);
        context.agent = context.agent.max(other.agent);
    }
}

fn message_workspace(message: &UnifiedMessage) -> Option<WorkspaceEvidence> {
    let key = message.workspace_key.as_deref()?;
    Some(WorkspaceEvidence {
        key: key.to_string(),
        label: message.workspace_label.as_deref().map(str::to_string),
        rank: message
            .copilot_context
            .and_then(|context| context.workspace)
            .unwrap_or(WorkspaceRank::Repository),
    })
}

fn merge_message_workspace(existing: &mut UnifiedMessage, other: &UnifiedMessage) {
    let Some(workspace) =
        preferred_workspace(message_workspace(existing), message_workspace(other))
    else {
        return;
    };
    if let Some(context) = &mut existing.copilot_context {
        context.workspace = Some(workspace.rank);
    }
    existing.set_workspace(Some(workspace.key), workspace.label);
}

fn compare_messages(a: &UnifiedMessage, b: &UnifiedMessage) -> std::cmp::Ordering {
    let richness = |m: &UnifiedMessage| {
        let (model, session, agent) = context_present(m);
        u8::from(model) + u8::from(session) + u8::from(agent)
    };
    a.dedup_key
        .cmp(&b.dedup_key)
        .then_with(|| richness(b).cmp(&richness(a)))
        .then_with(|| context_present(a).cmp(&context_present(b)))
        .then_with(|| a.copilot_context.cmp(&b.copilot_context))
        .then_with(|| {
            (
                &a.model_id,
                &a.provider_id,
                &a.session_id,
                &a.agent,
                a.timestamp,
            )
                .cmp(&(
                    &b.model_id,
                    &b.provider_id,
                    &b.session_id,
                    &b.agent,
                    b.timestamp,
                ))
        })
}

/// Duplicate exports carry cumulative counts. Keep their per-field maxima, but
/// only report a rate if a complete snapshot supports the final input/read pair.
fn merge_snapshot_tokens(
    left: &TokenBreakdown,
    left_incomplete: bool,
    right: &TokenBreakdown,
    right_incomplete: bool,
) -> (TokenBreakdown, bool) {
    // Reversing normalization gives max(reported input, reported reads). For
    // over-reported reads this yields the same nonnegative uncached input.
    let left_input = left.input.saturating_add(left.cache_read);
    let right_input = right.input.saturating_add(right.cache_read);
    let input = left_input.max(right_input);
    let read = left.cache_read.max(right.cache_read);
    let left_covers = !left_incomplete && (left_input, left.cache_read) == (input, read);
    let right_covers = !right_incomplete && (right_input, right.cache_read) == (input, read);
    let tokens = normalize_input_tokens(
        input,
        left.output.max(right.output),
        read,
        left.cache_write.max(right.cache_write),
        left.reasoning.max(right.reasoning),
    );
    (tokens, !(left_covers || right_covers))
}

/// Merge cached or freshly parsed snapshots across OTEL files. A stable key
/// uses explicit provenance to fill missing attribution while retaining
/// conflicting populated attribution or timestamps instead of choosing one.
/// Per-file candidate merging still owns richer partial-boundary handling.
pub(crate) fn merge_copilot_messages(mut messages: Vec<UnifiedMessage>) -> Vec<UnifiedMessage> {
    // Canonical ordering makes both attribution and output independent of
    // file enumeration. Missingness participates even when display fallback
    // strings happen to equal an explicitly recorded value.
    messages.sort_by(compare_messages);
    let ambiguous = ambiguous_contexts(&messages);
    let mut merged: Vec<UnifiedMessage> = Vec::with_capacity(messages.len());
    let mut merged_ambiguous = Vec::with_capacity(messages.len());
    let mut indexes: HashMap<String, Vec<usize>> = HashMap::new();
    for (message, ambiguous) in messages.into_iter().zip(ambiguous) {
        let Some(key) = message.dedup_key.as_ref() else {
            merged.push(message);
            merged_ambiguous.push(ambiguous);
            continue;
        };
        let candidates = indexes.entry(key.clone()).or_default();
        let mut matching = candidates.iter().copied().filter(|&index| {
            if ambiguous || merged_ambiguous[index] {
                same_context(&merged[index], &message)
            } else {
                compatible_context(&merged[index], &message)
            }
        });
        let first = matching.next();
        let unique_match = first.filter(|_| matching.next().is_none());
        if let Some(index) = unique_match {
            let existing = &mut merged[index];
            enrich_context(existing, &message);
            (existing.tokens, existing.cache_hit_rate_incomplete) = merge_snapshot_tokens(
                &existing.tokens,
                existing.cache_hit_rate_incomplete,
                &message.tokens,
                message.cache_hit_rate_incomplete,
            );
            existing.duration_ms = existing.duration_ms.max(message.duration_ms);
            merge_message_workspace(existing, &message);
            if let Some(other) = message.copilot_request {
                if let Some(request) = &mut existing.copilot_request {
                    request.id = preferred_request_id(request.id.take(), other.id);
                    request.completed_at = request.completed_at.max(other.completed_at);
                } else {
                    existing.copilot_request = Some(other);
                }
            }
            // These OTEL rows have no provider-reported cost. The cached
            // lane must price the merged usage, not either earlier snapshot.
            existing.cost = 0.0;
            existing.cost_source = super::CostSource::Unknown;
        } else {
            candidates.push(merged.len());
            merged.push(message);
            merged_ambiguous.push(ambiguous);
        }
    }
    // Enrichment may change the sort fields, so canonicalize the result too.
    merged.sort_by(compare_messages);
    merged
}

fn preferred_request_id(a: Option<SharedStr>, b: Option<SharedStr>) -> Option<SharedStr> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    }
}

fn dedup_key(
    source: CopilotUsageSource,
    trace_id: Option<&str>,
    span_id: Option<&str>,
    turn_index: Option<i64>,
    session_id: &str,
    timestamp_ms: i64,
    index: usize,
) -> String {
    match source {
        CopilotUsageSource::ChatSpan | CopilotUsageSource::AgentSummarySpan => {
            match (trace_id, span_id) {
                (Some(trace_id), Some(span_id)) => format!("{trace_id}:{span_id}"),
                // Preserve span-id-only snapshot merging within a file.
                // `resolve` scopes this key to its source file because a bare
                // span ID does not identify a request across exports.
                (None, Some(span_id)) => format!("span:{session_id}:{span_id}"),
                _ => format!("span:{session_id}:{timestamp_ms}:{index}"),
            }
        }
        CopilotUsageSource::InferenceLog => match (trace_id, span_id) {
            (Some(trace_id), Some(span_id)) => format!("log:{trace_id}:{span_id}"),
            _ => format!("log:{session_id}:{timestamp_ms}:{index}"),
        },
        CopilotUsageSource::AgentTurnLog => {
            // When the record actually carries a turn.index, use it so the key
            // is stable across re-runs. Otherwise fall back to the line index
            // so two turn-less agent-turn records in the same trace do not
            // collide on a `0` sentinel.
            let turn_part = turn_index
                .map(|value| value.to_string())
                .unwrap_or_else(|| format!("idx-{index}"));
            if let Some(trace_id) = trace_id {
                format!("agent-turn:{trace_id}:{turn_part}")
            } else {
                format!("agent-turn:{session_id}:{turn_part}:{index}")
            }
        }
    }
}

fn attr_str<'a>(attributes: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    attributes.get(key).and_then(Value::as_str)
}

fn attr_i64(attributes: &Map<String, Value>, key: &str) -> i64 {
    attributes
        .get(key)
        .and_then(value_as_i64)
        .unwrap_or(0)
        .max(0)
}

fn attr_i64_first(attributes: &Map<String, Value>, keys: &[&str]) -> i64 {
    keys.iter()
        .map(|key| attr_i64(attributes, key))
        .find(|value| *value > 0)
        .unwrap_or(0)
}

pub(crate) fn normalize_input_tokens(
    input: i64,
    output: i64,
    cache_read: i64,
    cache_write: i64,
    reasoning: i64,
) -> TokenBreakdown {
    // OTEL reports input_tokens inclusive of cache reads. Normalize only the
    // cached-read portion out of input, but preserve the reported cache buckets
    // intact because pricing totals account for them separately.
    let cache_read_for_input = cache_read.max(0).min(input.max(0));

    TokenBreakdown {
        input: input.saturating_sub(cache_read_for_input).max(0),
        output: output.max(0),
        cache_read: cache_read.max(0),
        cache_write: cache_write.max(0),
        cache_write_1h: 0,
        reasoning: reasoning.max(0),
    }
}

fn first_non_empty_attr<'a>(attributes: &'a Map<String, Value>, keys: &[&str]) -> Option<&'a str> {
    keys.iter()
        .filter_map(|key| attributes.get(*key).and_then(Value::as_str))
        // Return the trimmed slice: callers store this value directly (model,
        // agent id), and a surrounding-whitespace variant like
        // " github.copilot.default " must match the same normalization branch
        // as the trimmed form — otherwise it bypasses agent-name normalization.
        .map(str::trim)
        .find(|value| !value.is_empty())
}

fn best_session_attr(attributes: &Map<String, Value>) -> Option<(&str, SessionIdPriority)> {
    SESSION_ATTRS
        .iter()
        .filter_map(|(key, priority)| {
            let value = attributes.get(*key).and_then(Value::as_str)?;
            if value.trim().is_empty() {
                return None;
            }

            Some((value, *priority))
        })
        .max_by_key(|(_, priority)| *priority)
}

fn record_body(value: &Value) -> Option<&str> {
    value
        .get("body")
        .and_then(Value::as_str)
        .or_else(|| value.get("_body").and_then(Value::as_str))
}

fn value_as_i64(value: &Value) -> Option<i64> {
    value
        .as_i64()
        .or_else(|| value.as_u64().and_then(|value| i64::try_from(value).ok()))
        .or_else(|| value.as_f64().map(|value| value as i64))
        .or_else(|| value.as_str().and_then(|value| value.parse::<i64>().ok()))
}

fn timestamp_ms_from_record(value: &Value) -> Option<i64> {
    value
        .get("startTime")
        .and_then(timestamp_ms_from_value)
        .or_else(|| {
            // When only endTime is available, back-calculate the start if duration is known.
            let end_ms = value.get("endTime").and_then(timestamp_ms_from_value)?;
            let duration = duration_ms_from_record(value).unwrap_or(0);
            Some(end_ms.saturating_sub(duration))
        })
        .or_else(|| value.get("hrTime").and_then(timestamp_ms_from_value))
        .or_else(|| value.get("_hrTime").and_then(timestamp_ms_from_value))
        .or_else(|| value.get("time").and_then(timestamp_ms_from_value))
        .or_else(|| value.get("timestamp").and_then(timestamp_ms_from_scalar))
        .or_else(|| {
            value
                .get("observedTimestamp")
                .and_then(timestamp_ms_from_scalar)
        })
        .or_else(|| {
            value
                .get("timeUnixNano")
                .and_then(timestamp_ms_from_unix_nanos)
        })
}

fn duration_ms_from_record(value: &Value) -> Option<i64> {
    if let (Some(start_ms), Some(end_ms)) = (
        value.get("startTime").and_then(timestamp_ms_from_value),
        value.get("endTime").and_then(timestamp_ms_from_value),
    ) {
        let duration = end_ms.saturating_sub(start_ms);
        if duration > 0 {
            return Some(duration);
        }
    }

    value.get("duration").and_then(duration_ms_from_value)
}

fn duration_ms_from_value(value: &Value) -> Option<i64> {
    if let Some(parts) = value.as_array() {
        let seconds = parts.first().and_then(value_as_i64)?;
        let nanos = parts.get(1).and_then(value_as_i64).unwrap_or(0);
        let duration = seconds
            .saturating_mul(1000)
            .saturating_add(nanos / 1_000_000);
        return (duration > 0).then_some(duration);
    }

    let duration = value
        .as_f64()
        .or_else(|| value.as_str().and_then(|value| value.parse::<f64>().ok()))?;
    if !duration.is_finite() || duration <= 0.0 {
        return None;
    }

    let duration_ms = if duration >= 1_000_000.0 {
        (duration / 1_000_000.0) as i64
    } else {
        duration as i64
    };
    (duration_ms > 0).then_some(duration_ms)
}

fn timestamp_ms_from_value(value: &Value) -> Option<i64> {
    let parts = value.as_array()?;
    let seconds = parts.first().and_then(value_as_i64)?;
    let nanos = parts.get(1).and_then(value_as_i64)?;
    Some(seconds.saturating_mul(1000) + nanos / 1_000_000)
}

fn timestamp_ms_from_scalar(value: &Value) -> Option<i64> {
    let raw = value_as_i64(value)?;
    Some(match raw.abs() {
        100_000_000_000_000_000.. => raw / 1_000_000,
        100_000_000_000_000.. => raw / 1_000,
        100_000_000_000.. => raw,
        _ => raw.saturating_mul(1000),
    })
}

fn timestamp_ms_from_unix_nanos(value: &Value) -> Option<i64> {
    // OTel `timeUnixNano` is unsigned-by-spec; a negative or zero value is
    // malformed. Refuse it and let the caller fall through to the next
    // timestamp source (or the file modified time) instead of producing a
    // pre-1970 timestamp downstream.
    value_as_i64(value)
        .filter(|raw| *raw > 0)
        .map(|raw| raw / 1_000_000)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use tempfile::NamedTempFile;

    fn create_test_file(content: &str) -> NamedTempFile {
        let mut file = NamedTempFile::new().unwrap();
        file.write_all(content.as_bytes()).unwrap();
        file.flush().unwrap();
        file
    }

    fn snapshot_message(input: i64, cache_read: i64) -> UnifiedMessage {
        UnifiedMessage::new_with_dedup(
            "copilot",
            "gpt-4o",
            "openai",
            "session",
            1_775_934_260_000,
            normalize_input_tokens(input, 2, cache_read, 3, 4),
            0.0,
            Some("trace:span".to_string()),
        )
    }

    fn context_snapshot(
        model: Option<&str>,
        session: Option<&str>,
        agent: Option<&str>,
    ) -> UnifiedMessage {
        let mut attrs =
            serde_json::json!({"gen_ai.operation.name":"chat", "gen_ai.usage.input_tokens":100});
        for (key, value) in [
            ("gen_ai.response.model", model),
            ("gen_ai.conversation.id", session),
            ("gen_ai.agent.id", agent),
        ] {
            if let Some(value) = value {
                attrs[key] = value.into();
            }
        }
        let file = create_test_file(
            &serde_json::json!({
                "type":"span", "traceId":"trace", "spanId":"span", "name":"chat",
                "startTime":[1775934260i64,0], "attributes": attrs
            })
            .to_string(),
        );
        parse_copilot_file(file.path()).pop().unwrap()
    }

    #[test]
    fn parser_extracts_cwd_and_project_resource_attributes() {
        let file = create_test_file(
            &serde_json::json!({
                "type":"span",
                "traceId":"trace-workspace",
                "spanId":"span-workspace",
                "name":"chat test-model",
                "resource":{"_rawAttributes":[["cwd","/workspaces/tokscale"],["project.name","tokscale"]]},
                "attributes":{"gen_ai.operation.name":"chat","gen_ai.response.model":"test-model","gen_ai.usage.input_tokens":10,"gen_ai.usage.output_tokens":5}
            }).to_string(),
        );

        let message = parse_copilot_file(file.path()).pop().unwrap();
        assert_eq!(
            message.workspace_key.as_deref(),
            Some("/workspaces/tokscale")
        );
        assert_eq!(message.workspace_label.as_deref(), Some("tokscale"));
    }

    #[test]
    fn parser_extracts_git_repository_as_project_fallback() {
        let file = create_test_file(
            &serde_json::json!({
                "type":"span",
                "traceId":"trace-git",
                "spanId":"span-git",
                "name":"invoke_agent GitHub Copilot Chat",
                "attributes":{"gen_ai.operation.name":"invoke_agent","github.copilot.git.repository":"https://github.com/twsl/tokscale.git","gen_ai.usage.input_tokens":10,"gen_ai.usage.output_tokens":5}
            }).to_string(),
        );

        let message = parse_copilot_file(file.path()).pop().unwrap();
        assert_eq!(
            message.workspace_key.as_deref(),
            Some("github.com/twsl/tokscale")
        );
        assert_eq!(message.workspace_label.as_deref(), Some("tokscale"));
    }

    fn parse_workspace_records(records: &[serde_json::Value]) -> UnifiedMessage {
        let content = records
            .iter()
            .map(serde_json::Value::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        let file = create_test_file(&content);
        let mut messages = parse_copilot_file(file.path());
        assert_eq!(messages.len(), 1);
        messages.pop().unwrap()
    }

    fn workspace_chat_span() -> serde_json::Value {
        serde_json::json!({
            "type":"span",
            "traceId":"11111111111111111111111111111111",
            "spanId":"2222222222222222",
            "name":"chat gpt-4o",
            "startTime":[1775934260i64,0],
            "attributes":{"gen_ai.operation.name":"chat","gen_ai.response.model":"gpt-4o","gen_ai.usage.input_tokens":10}
        })
    }

    fn workspace_of(message: &UnifiedMessage) -> (Option<&str>, Option<&str>) {
        (
            message.workspace_key.as_deref(),
            message.workspace_label.as_deref(),
        )
    }

    #[test]
    fn untraced_sdk_log_uses_its_own_resource_cwd() {
        // Emitted by @opentelemetry/sdk-logs 0.212.0 outside an active span:
        // the resource is attached, spanContext is not.
        let record: serde_json::Value = serde_json::from_str(
            r#"{"hrTime":[1795277048,930000000],"hrTimeObserved":[1795277048,930000000],"resource":{"_rawAttributes":[["service.name","copilot-chat"],["cwd","/workspaces/repo"],["project.name","repo"]],"_asyncAttributesPending":false},"instrumentationScope":{"name":"copilot-chat"},"attributes":{"event.name":"gen_ai.client.inference.operation.details","gen_ai.response.model":"gpt-4o","gen_ai.usage.input_tokens":10},"_body":"GenAI inference: gpt-4o","totalAttributesCount":3,"_isReadonly":true,"_logRecordLimits":{"attributeCountLimit":128,"attributeValueLengthLimit":null}}"#,
        )
        .unwrap();

        let message = parse_workspace_records(&[record]);
        assert_eq!(message.tokens.input, 10);
        assert_eq!(
            workspace_of(&message),
            (Some("/workspaces/repo"), Some("repo"))
        );
    }

    #[test]
    fn empty_resource_project_name_falls_back_to_workspace_name() {
        let mut record = workspace_chat_span();
        record["resource"] =
            serde_json::json!({"_rawAttributes":[["project.name",""],["workspace.name","repo"]]});

        let message = parse_workspace_records(&[record]);
        assert_eq!(workspace_of(&message), (Some("repo"), Some("repo")));
    }

    #[test]
    fn resource_repository_url_names_the_workspace() {
        let mut record = workspace_chat_span();
        record["resource"] = serde_json::json!({"_rawAttributes":[["vcs.repository.url","https://example.org/org/project.git"]]});

        let message = parse_workspace_records(&[record]);
        assert_eq!(
            workspace_of(&message),
            (Some("example.org/org/project"), Some("project"))
        );
    }

    #[test]
    fn invoke_agent_remote_url_attributes_the_same_trace_chat() {
        let mut invoke = workspace_chat_span();
        invoke["name"] = serde_json::json!("invoke_agent GitHub Copilot Chat");
        invoke["spanId"] = serde_json::json!("3333333333333333");
        invoke["attributes"] = serde_json::json!({
            "gen_ai.operation.name":"invoke_agent",
            "copilot_chat.repo.remote_url":"https://github.com/org/tokscale"
        });

        let message = parse_workspace_records(&[workspace_chat_span(), invoke]);
        assert_eq!(
            workspace_of(&message),
            (Some("github.com/org/tokscale"), Some("tokscale"))
        );
    }

    #[test]
    fn explicit_cwd_outranks_an_earlier_repository_in_the_trace() {
        let mut chat = workspace_chat_span();
        chat["attributes"]["vcs.repository.url"] =
            serde_json::json!("https://example.org/org/project.git");
        let mut tool = workspace_chat_span();
        tool["name"] = serde_json::json!("execute_tool");
        tool["spanId"] = serde_json::json!("4444444444444444");
        tool["attributes"] = serde_json::json!({"cwd":"/workspaces/project"});

        let message = parse_workspace_records(&[chat, tool]);
        assert_eq!(
            workspace_of(&message),
            (Some("/workspaces/project"), Some("project"))
        );
    }

    #[test]
    fn repository_url_drops_credentials_query_and_fragment() {
        for url in [
            "https://alice:s3cret@github.com/org/repo.git?token=abc#frag",
            "ssh://git@github.com:22/org/repo.git",
            "git@github.com:org/repo.git",
        ] {
            let mut record = workspace_chat_span();
            record["attributes"]["copilot_chat.repo.remote_url"] = serde_json::json!(url);

            let message = parse_workspace_records(&[record]);
            assert_eq!(
                workspace_of(&message),
                (Some("github.com/org/repo"), Some("repo")),
                "{url}"
            );
        }
    }

    #[test]
    fn cross_file_merge_keeps_each_label_with_its_key() {
        let mut root = workspace_chat_span();
        root["attributes"]["cwd"] = serde_json::json!("/");
        let mut project = workspace_chat_span();
        project["attributes"]["cwd"] = serde_json::json!("/project");
        let root = parse_workspace_records(&[root]);
        let project = parse_workspace_records(&[project]);

        for rows in [
            vec![root.clone(), project.clone()],
            vec![project.clone(), root.clone()],
        ] {
            let merged = merge_copilot_messages(rows);
            assert_eq!(merged.len(), 1);
            assert_eq!(workspace_of(&merged[0]), (Some("/"), None));
        }
    }

    #[test]
    fn file_path_attributes_do_not_probe_the_local_filesystem() {
        let repo = tempfile::TempDir::new().unwrap();
        std::fs::create_dir(repo.path().join(".git")).unwrap();
        let file_path = repo.path().join("src").join("main.rs");
        let mut record = workspace_chat_span();
        record["attributes"]["file_path"] = serde_json::json!(file_path.to_string_lossy());

        let message = parse_workspace_records(&[record]);
        assert_eq!(workspace_of(&message), (None, None));
    }

    #[test]
    fn rotation_context_fills_only_missing_values_in_either_order() {
        let rich = context_snapshot(Some("gpt-4o"), Some("session"), Some("agent"));
        for sparse in [
            context_snapshot(None, None, None),
            context_snapshot(None, Some("session"), Some("agent")),
            context_snapshot(Some("gpt-4o"), None, Some("agent")),
            context_snapshot(Some("gpt-4o"), Some("session"), None),
        ] {
            for rows in [
                vec![sparse.clone(), rich.clone()],
                vec![rich.clone(), sparse.clone()],
            ] {
                let merged = merge_copilot_messages(rows);
                assert_eq!(merged, vec![rich.clone()]);
            }
        }
    }

    #[test]
    fn rotation_context_preserves_populated_conflicts_even_fallback_lookalikes() {
        let rich = context_snapshot(Some("gpt-4o"), Some("session"), Some("agent"));
        for conflicting in [
            context_snapshot(Some("unknown"), Some("session"), Some("agent")),
            context_snapshot(Some("gpt-4o"), Some("trace"), Some("agent")),
            context_snapshot(Some("gpt-4o"), Some("session"), Some("different")),
        ] {
            for rows in [
                vec![rich.clone(), conflicting.clone()],
                vec![conflicting.clone(), rich.clone()],
            ] {
                assert_eq!(merge_copilot_messages(rows).len(), 2);
            }
        }
    }

    #[test]
    fn rotation_missing_context_does_not_bridge_two_populated_conflicts() {
        let a = context_snapshot(Some("gpt-4o"), Some("session"), Some("agent"));
        let b = context_snapshot(Some("claude-sonnet-4"), Some("session"), Some("agent"));
        let sparse = context_snapshot(None, None, None);
        let expected = merge_copilot_messages(vec![a.clone(), b.clone(), sparse.clone()]);
        for rows in [
            vec![sparse.clone(), a.clone(), b.clone()],
            vec![b.clone(), sparse.clone(), a.clone()],
            vec![b, a, sparse],
        ] {
            assert_eq!(merge_copilot_messages(rows), expected);
        }
        assert_eq!(
            expected.len(),
            3,
            "ambiguous missing attribution must not choose a conflicting owner"
        );
        let mut repeated = expected.clone();
        repeated.extend(expected.clone());
        assert_eq!(merge_copilot_messages(repeated), expected);
    }

    #[test]
    fn rotation_disjoint_context_does_not_choose_an_ambiguous_agent() {
        let model = context_snapshot(Some("gpt-4o"), None, None);
        let agent_a = context_snapshot(None, None, Some("agent-a"));
        let agent_b = context_snapshot(None, None, Some("agent-b"));
        for rows in [
            vec![model.clone(), agent_a.clone(), agent_b.clone()],
            vec![agent_b, model, agent_a],
        ] {
            let result = merge_copilot_messages(rows);
            assert_eq!(
                result.len(),
                3,
                "a model-only row is compatible with both conflicting agents"
            );
            assert_eq!(result.iter().filter(|m| m.agent.is_none()).count(), 1);
        }
    }

    #[test]
    fn rotation_ambiguous_existing_group_is_not_enriched_later() {
        let rows = vec![
            context_snapshot(None, None, Some("agent-a")),
            context_snapshot(None, None, Some("agent-b")),
            context_snapshot(None, Some("session-a"), Some("agent-a")),
            context_snapshot(Some("gpt-4o"), Some("session-a"), None),
        ];
        let merged = merge_copilot_messages(rows.clone());
        assert_eq!(merged.len(), 3);
        assert_eq!(merge_copilot_messages(merged.clone()), merged);
        let mut repeated = merged.clone();
        repeated.extend(rows);
        assert_eq!(merge_copilot_messages(repeated), merged);
    }

    #[test]
    fn rotation_context_merge_is_idempotent_across_partial_attribution_profiles() {
        let mut profiles = Vec::new();
        for model in 0..3 {
            for session in 0..3 {
                for agent in 0..3 {
                    let mut row = snapshot_message(100, 0);
                    row.model_id = format!("model-{model}").into();
                    row.session_id = format!("session-{session}").into();
                    row.agent = (agent != 0)
                        .then(|| format!("agent-{agent}"))
                        .map(crate::sessions::SharedStr::from);
                    let origin = |value| {
                        if value == 0 {
                            ContextOrigin::Missing
                        } else {
                            ContextOrigin::Record
                        }
                    };
                    row.copilot_context = Some(CopilotContextProvenance {
                        model: origin(model),
                        session: origin(session),
                        agent: origin(agent),
                        workspace: None,
                    });
                    profiles.push(row);
                }
            }
        }
        for a in 0..profiles.len() {
            for b in a + 1..profiles.len() {
                for c in b + 1..profiles.len() {
                    for d in c + 1..profiles.len() {
                        let rows = vec![
                            profiles[a].clone(),
                            profiles[b].clone(),
                            profiles[c].clone(),
                            profiles[d].clone(),
                        ];
                        let merged = merge_copilot_messages(rows.clone());
                        let mut reverse = rows.clone();
                        reverse.reverse();
                        assert_eq!(
                            merge_copilot_messages(reverse),
                            merged,
                            "permutation {a}/{b}/{c}/{d}"
                        );
                        assert_eq!(
                            merge_copilot_messages(merged.clone()),
                            merged,
                            "idempotence {a}/{b}/{c}/{d}"
                        );
                        let mut repeated = rows.clone();
                        repeated.extend(rows);
                        assert_eq!(
                            merge_copilot_messages(repeated),
                            merged,
                            "duplicate snapshots {a}/{b}/{c}/{d}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn duplicate_snapshot_hit_rate_requires_coverage_of_the_merged_counts() {
        let span = |input, read: Option<i64>| {
            let mut attrs = serde_json::json!({
                "gen_ai.operation.name": "chat", "gen_ai.usage.input_tokens": input,
                "gen_ai.usage.output_tokens": 1
            });
            if let Some(read) = read {
                attrs["gen_ai.usage.cache_read.input_tokens"] = read.into();
            }
            serde_json::json!({
                "type":"span", "traceId":"trace", "spanId":"span", "name":"chat",
                "startTime":[1775934260i64,0], "attributes": attrs
            })
            .to_string()
        };
        for (a, b, incomplete) in [
            (span(100, None), span(100, Some(40)), false),
            (span(100, None), span(100, Some(0)), false),
            (span(100, None), span(100, None), true),
            (span(200, None), span(100, Some(40)), true),
            (span(10, Some(150)), span(100, Some(40)), true),
        ] {
            for (first, second) in [(&a, &b), (&b, &a)] {
                let both = create_test_file(&format!("{first}\n{second}"));
                let same_file = parse_copilot_file(both.path());
                let separate = [first, second]
                    .into_iter()
                    .flat_map(|row| {
                        let file = create_test_file(row);
                        parse_copilot_file(file.path())
                    })
                    .collect();
                let cross_file = merge_copilot_messages(separate);
                for rows in [same_file, cross_file] {
                    assert_eq!(rows.len(), 1);
                    assert_eq!(
                        rows[0].cache_hit_rate_incomplete, incomplete,
                        "{first}\n{second}"
                    );
                }
            }
        }
    }

    #[test]
    fn cross_file_copilot_normalized_merge_matches_inclusive_input_maxima() {
        // Include over-reported cache reads and the i64 boundary. Testing
        // normalized-input maxima alone would miss the late-cache regression.
        let values = [0, 1, 10, 1000, i64::MAX];
        for input_a in values {
            for cache_a in values {
                for input_b in values {
                    for cache_b in values {
                        let a = snapshot_message(input_a, cache_a);
                        let b = snapshot_message(input_b, cache_b);
                        let expected = normalize_input_tokens(
                            input_a.max(input_b),
                            2,
                            cache_a.max(cache_b),
                            3,
                            4,
                        );
                        let forward = merge_copilot_messages(vec![a.clone(), b.clone()]);
                        let reverse = merge_copilot_messages(vec![b.clone(), a.clone()]);
                        assert_eq!(forward, reverse);
                        assert_eq!(forward.len(), 1);
                        assert_eq!(forward[0].tokens, expected);
                        assert_eq!(
                            merge_copilot_messages(vec![forward[0].clone(), a, b]),
                            forward
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn cross_file_copilot_merge_is_associative_for_partial_snapshots() {
        let a = snapshot_message(1000, 0);
        let b = snapshot_message(1000, 500);
        let mut c = snapshot_message(1200, 200);
        c.tokens.output = 20;
        c.tokens.cache_write = 30;
        c.tokens.reasoning = 40;
        c.duration_ms = Some(5000);
        let expected = merge_copilot_messages(vec![a.clone(), b.clone(), c.clone()]);
        for order in [
            vec![a.clone(), c.clone(), b.clone()],
            vec![b.clone(), a.clone(), c.clone()],
            vec![b.clone(), c.clone(), a.clone()],
            vec![c.clone(), a.clone(), b.clone()],
            vec![c.clone(), b.clone(), a.clone()],
        ] {
            assert_eq!(merge_copilot_messages(order), expected);
        }
        let mut grouped = merge_copilot_messages(vec![a, b]);
        grouped.push(c);
        assert_eq!(merge_copilot_messages(grouped), expected);
        assert_eq!(expected[0].tokens.input, 700);
        assert_eq!(expected[0].tokens.cache_read, 500);
        assert_eq!(expected[0].tokens.output, 20);
        assert_eq!(expected[0].duration_ms, Some(5000));
    }

    #[test]
    fn cross_file_copilot_merge_preserves_ambiguous_attribution_and_timing() {
        let original = snapshot_message(1000, 0);
        let mut variants = Vec::new();
        let mut changed = original.clone();
        changed.model_id = "different-model".to_string().into();
        variants.push(changed);
        let mut changed = original.clone();
        changed.provider_id = "different-provider".to_string().into();
        variants.push(changed);
        let mut changed = original.clone();
        changed.session_id = "different-session".to_string().into();
        variants.push(changed);
        let mut changed = original.clone();
        changed.agent = Some("direct-agent".to_string().into());
        variants.push(changed);
        let mut changed = original.clone();
        changed.timestamp += 1000;
        variants.push(changed);
        for changed in variants {
            let forward = merge_copilot_messages(vec![original.clone(), changed.clone()]);
            let reverse = merge_copilot_messages(vec![changed.clone(), original.clone()]);
            assert_eq!(forward, reverse);
            assert_eq!(forward.len(), 2);
            assert!(forward.contains(&original));
            assert!(forward.contains(&changed));
        }
    }

    #[test]
    fn cross_file_copilot_scopes_incomplete_identities() {
        let span = serde_json::json!({
            "type": "span", "name": "chat gpt-4o", "startTime": [1775934260i64, 0],
            "attributes": {"gen_ai.operation.name": "chat", "gen_ai.response.model": "gpt-4o", "gen_ai.conversation.id": "session", "gen_ai.usage.input_tokens": 10}
        });
        let mut zero_span = span.clone();
        zero_span["traceId"] = "00000000000000000000000000000000".into();
        zero_span["spanId"] = "0000000000000000".into();
        let mut stable_span = span.clone();
        stable_span["spanId"] = "stable-span".into();
        let mut turn = serde_json::json!({
            "hrTime": [1775934260i64, 0], "traceId": "turn-trace",
            "attributes": {"event.name": "copilot_chat.agent.turn", "gen_ai.request.model": "gpt-4o", "gen_ai.conversation.id": "session", "gen_ai.usage.input_tokens": 10},
            "_body": "copilot_chat.agent.turn"
        });
        let anonymous_turn = turn.clone();
        turn["attributes"]["turn.index"] = 1.into();
        let mut untraced_turn = turn.clone();
        untraced_turn.as_object_mut().unwrap().remove("traceId");
        let mut inference = serde_json::json!({
            "hrTime": [1775934260i64, 0], "traceId": "inference-trace",
            "attributes": {"event.name": "gen_ai.client.inference.operation.details", "gen_ai.response.model": "gpt-4o", "gen_ai.conversation.id": "session", "gen_ai.usage.input_tokens": 10},
            "_body": "GenAI inference: gpt-4o"
        });
        let anonymous_inference = inference.clone();
        inference["spanId"] = "inference-span".into();
        for (record, expected_count) in [
            (span, 2),
            (zero_span, 2),
            (stable_span, 2),
            (anonymous_turn, 2),
            (turn, 1),
            (untraced_turn, 2),
            (anonymous_inference, 2),
            (inference, 1),
        ] {
            let first = create_test_file(&record.to_string());
            let second = create_test_file(&record.to_string());
            let mut messages = parse_copilot_file(first.path());
            assert_eq!(messages.len(), 1, "{record}");
            assert_eq!(messages, parse_copilot_file(first.path()));
            messages.extend(parse_copilot_file(second.path()));
            assert_eq!(
                merge_copilot_messages(messages).len(),
                expected_count,
                "{record}"
            );
        }
    }

    #[test]
    fn span_id_only_snapshots_still_merge_within_the_same_file() {
        for operation in ["chat", "invoke_agent"] {
            let record = |input| {
                serde_json::json!({
                    "type": "span", "name": operation, "spanId": "same-span",
                    "startTime": [1775934260i64, 0],
                    "attributes": {"gen_ai.operation.name": operation, "gen_ai.response.model": "gpt-4o",
                        "gen_ai.conversation.id": "session", "gen_ai.usage.input_tokens": input}
                })
            };
            let file = create_test_file(&format!("{}\n{}\n", record(100), record(200)));
            let messages = parse_copilot_file(file.path());
            assert_eq!(messages.len(), 1, "{operation}");
            assert_eq!(messages[0].tokens.input, 200, "{operation}");
        }
    }

    #[test]
    fn test_parse_copilot_chat_span() {
        let content = r#"{"type":"metric","name":"gen_ai.client.token.usage"}
{"type":"span","traceId":"trace-1","spanId":"span-1","name":"chat claude-sonnet-4","startTime":[1775934260,133000000],"endTime":[1775934264,967317833],"attributes":{"gen_ai.operation.name":"chat","gen_ai.request.model":"claude-sonnet-4","gen_ai.response.model":"claude-sonnet-4","gen_ai.conversation.id":"conv-1","gen_ai.usage.input_tokens":19452,"gen_ai.usage.output_tokens":281,"gen_ai.usage.cache_read.input_tokens":123,"gen_ai.usage.reasoning.output_tokens":128,"github.copilot.interaction_id":"interaction-1"}}"#;
        let file = create_test_file(content);

        let messages = parse_copilot_file(file.path());

        assert_eq!(messages.len(), 1);
        let message = &messages[0];
        assert_eq!(message.client, "copilot");
        assert_eq!(message.model_id, "claude-sonnet-4");
        assert_eq!(message.provider_id, "anthropic");
        assert_eq!(message.session_id, "conv-1");
        assert_eq!(message.tokens.input, 19_329);
        assert_eq!(message.tokens.output, 281);
        assert_eq!(message.tokens.cache_read, 123);
        assert_eq!(message.tokens.reasoning, 128);
        assert_eq!(message.timestamp, 1_775_934_260_133);
        assert_eq!(message.duration_ms, Some(4834));
        assert_eq!(message.dedup_key.as_deref(), Some("trace-1:span-1"));
    }

    #[test]
    fn test_parse_copilot_ignores_non_chat_spans() {
        let content = r#"{"type":"span","traceId":"trace-1","spanId":"tool-1","name":"execute_tool rg","attributes":{"gen_ai.operation.name":"execute_tool","gen_ai.tool.name":"rg"}}
{"type":"span","traceId":"trace-1","spanId":"invoke-1","name":"invoke_agent","attributes":{"gen_ai.operation.name":"invoke_agent","gen_ai.usage.input_tokens":999,"gen_ai.usage.output_tokens":111}}
{"type":"span","traceId":"trace-1","spanId":"chat-1","name":"chat gpt-5.4-mini","endTime":[1775934264,967317833],"attributes":{"gen_ai.operation.name":"chat","gen_ai.response.model":"gpt-5.4-mini","gen_ai.usage.input_tokens":10,"gen_ai.usage.output_tokens":5}}"#;
        let file = create_test_file(content);

        let messages = parse_copilot_file(file.path());

        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].dedup_key.as_deref(), Some("trace-1:chat-1"));
        assert_eq!(messages[0].tokens.input, 10);
        assert_eq!(messages[0].tokens.output, 5);
    }

    #[test]
    fn test_parse_copilot_falls_back_to_trace_and_provider() {
        let content = r#"{"type":"span","traceId":"trace-fallback","spanId":"span-fallback","name":"chat custom-model","attributes":{"gen_ai.operation.name":"chat","gen_ai.request.model":"custom-model","gen_ai.usage.input_tokens":"7","gen_ai.usage.output_tokens":"9"}}"#;
        let file = create_test_file(content);

        let messages = parse_copilot_file(file.path());

        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].provider_id, "github-copilot");
        assert_eq!(messages[0].session_id, "trace-fallback");
        assert_eq!(messages[0].tokens.input, 7);
        assert_eq!(messages[0].tokens.output, 9);
    }

    #[test]
    fn test_parse_copilot_normalizes_only_cache_read_from_input() {
        let content = r#"{"type":"span","traceId":"trace-cache","spanId":"span-cache","name":"chat gpt-5.4","endTime":[1775934264,967317833],"attributes":{"gen_ai.operation.name":"chat","gen_ai.response.model":"gpt-5.4","gen_ai.usage.input_tokens":1000,"gen_ai.usage.output_tokens":20,"gen_ai.usage.cache_read.input_tokens":200,"gen_ai.usage.cache_write.input_tokens":50}}"#;
        let file = create_test_file(content);

        let messages = parse_copilot_file(file.path());

        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].tokens.input, 800);
        assert_eq!(messages[0].tokens.output, 20);
        assert_eq!(messages[0].tokens.cache_read, 200);
        assert_eq!(messages[0].tokens.cache_write, 50);
        assert!(!messages[0].cache_hit_rate_incomplete);
    }

    #[test]
    fn test_parse_copilot_clamps_only_cache_read_to_input() {
        let content = r#"{"type":"span","traceId":"trace-clamp","spanId":"span-clamp","name":"chat gpt-5.4-mini","endTime":[1775934264,967317833],"attributes":{"gen_ai.operation.name":"chat","gen_ai.response.model":"gpt-5.4-mini","gen_ai.usage.input_tokens":100,"gen_ai.usage.output_tokens":5,"gen_ai.usage.cache_read.input_tokens":90,"gen_ai.usage.cache_write.input_tokens":20}}"#;
        let file = create_test_file(content);

        let messages = parse_copilot_file(file.path());

        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].tokens.input, 10);
        assert_eq!(messages[0].tokens.cache_read, 90);
        assert_eq!(messages[0].tokens.cache_write, 20);
    }

    #[test]
    fn test_parse_copilot_keeps_cache_only_message() {
        let content = r#"{"type":"span","traceId":"trace-zero","spanId":"span-zero","name":"chat gpt-5.4-mini","endTime":[1775934264,967317833],"attributes":{"gen_ai.operation.name":"chat","gen_ai.response.model":"gpt-5.4-mini","gen_ai.usage.input_tokens":0,"gen_ai.usage.cache_read.input_tokens":50,"gen_ai.usage.cache_write.input_tokens":20}}"#;
        let file = create_test_file(content);

        let messages = parse_copilot_file(file.path());

        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].tokens.input, 0);
        assert_eq!(messages[0].tokens.cache_read, 50);
        assert_eq!(messages[0].tokens.cache_write, 20);
    }

    #[test]
    fn test_parse_copilot_keeps_cache_read_when_input_is_missing() {
        let content = r#"{"type":"span","traceId":"trace-cache-read","spanId":"span-cache-read","name":"chat gpt-5.4-mini","endTime":[1775934264,967317833],"attributes":{"gen_ai.operation.name":"chat","gen_ai.response.model":"gpt-5.4-mini","gen_ai.usage.cache_read.input_tokens":50}}"#;
        let file = create_test_file(content);

        let messages = parse_copilot_file(file.path());

        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].tokens.input, 0);
        assert_eq!(messages[0].tokens.cache_read, 50);
        assert_eq!(messages[0].tokens.cache_write, 0);
        assert!(messages[0].cache_hit_rate_incomplete);
    }

    #[test]
    fn test_parse_copilot_cli_underscore_cache_attributes() {
        // Copilot CLI OTEL emits cache fields with underscores instead of dots:
        // gen_ai.usage.cache_read_input_tokens / gen_ai.usage.cache_creation_input_tokens
        let content = r#"{"type":"span","traceId":"trace-cli","spanId":"span-cli","name":"chat claude-sonnet-4.6","endTime":[1775934264,967317833],"resource":{"attributes":{"service.name":"github-copilot","service.version":"1.0.62"}},"attributes":{"gen_ai.operation.name":"chat","gen_ai.provider.name":"github","gen_ai.request.model":"claude-sonnet-4.6","gen_ai.usage.input_tokens":21884,"gen_ai.usage.output_tokens":80,"gen_ai.usage.cache_creation_input_tokens":21881}}"#;
        let file = create_test_file(content);

        let messages = parse_copilot_file(file.path());

        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].tokens.cache_write, 21881);
        assert_eq!(messages[0].tokens.cache_read, 0);
    }

    #[test]
    fn test_parse_copilot_cli_underscore_cache_read_and_creation() {
        let content = r#"{"type":"span","traceId":"trace-cli2","spanId":"span-cli2","name":"chat claude-sonnet-4.6","endTime":[1775934264,967317833],"resource":{"attributes":{"service.name":"github-copilot"}},"attributes":{"gen_ai.operation.name":"chat","gen_ai.provider.name":"github","gen_ai.request.model":"claude-sonnet-4.6","gen_ai.usage.input_tokens":23000,"gen_ai.usage.output_tokens":120,"gen_ai.usage.cache_read_input_tokens":21881,"gen_ai.usage.cache_creation_input_tokens":1397}}"#;
        let file = create_test_file(content);

        let messages = parse_copilot_file(file.path());

        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].tokens.cache_read, 21881);
        assert_eq!(messages[0].tokens.cache_write, 1397);
    }

    #[test]
    fn test_parse_copilot_cli_sets_agent_from_invoke_agent_span() {
        // invoke_agent and chat spans share a traceId; gen_ai.agent.id from
        // invoke_agent should propagate to chat messages via TraceContext so
        // the Agents tab is populated for Copilot CLI sessions.
        let content = r#"{"type":"span","traceId":"trace-agent","spanId":"invoke-1","name":"invoke_agent","endTime":[1775934260,0],"attributes":{"gen_ai.operation.name":"invoke_agent","gen_ai.provider.name":"github","gen_ai.conversation.id":"conv-agent","gen_ai.request.model":"claude-sonnet-4.6","gen_ai.agent.id":"github.copilot.default","gen_ai.agent.version":"1.0.62"}}
{"type":"span","traceId":"trace-agent","spanId":"chat-1","name":"chat claude-sonnet-4.6","endTime":[1775934264,967317833],"attributes":{"gen_ai.operation.name":"chat","gen_ai.provider.name":"github","gen_ai.request.model":"claude-sonnet-4.6","gen_ai.response.model":"claude-sonnet-4.6","gen_ai.conversation.id":"conv-agent","gen_ai.usage.input_tokens":5000,"gen_ai.usage.output_tokens":100}}"#;
        let file = create_test_file(content);

        let messages = parse_copilot_file(file.path());

        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].agent.as_deref(), Some("github.copilot.default"));
    }

    #[test]
    fn test_parse_copilot_cli_trims_whitespace_agent_id() {
        // The invoke_agent span carries a gen_ai.agent.id padded with
        // surrounding whitespace. first_non_empty_attr must store the TRIMMED
        // value so the agent id matches the same normalization branch as a
        // clean " github.copilot.default" id (without trimming, the stored
        // agent would be " github.copilot.default " and bypass normalization).
        let content = r#"{"type":"span","traceId":"trace-ws","spanId":"invoke-ws","name":"invoke_agent","endTime":[1775934260,0],"attributes":{"gen_ai.operation.name":"invoke_agent","gen_ai.provider.name":"github","gen_ai.conversation.id":"conv-ws","gen_ai.request.model":"claude-sonnet-4.6","gen_ai.agent.id":"  github.copilot.default  "}}
{"type":"span","traceId":"trace-ws","spanId":"chat-ws","name":"chat claude-sonnet-4.6","endTime":[1775934264,967317833],"attributes":{"gen_ai.operation.name":"chat","gen_ai.provider.name":"github","gen_ai.request.model":"claude-sonnet-4.6","gen_ai.response.model":"claude-sonnet-4.6","gen_ai.conversation.id":"conv-ws","gen_ai.usage.input_tokens":5000,"gen_ai.usage.output_tokens":100}}"#;
        let file = create_test_file(content);

        let messages = parse_copilot_file(file.path());

        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].agent.as_deref(), Some("github.copilot.default"));
    }

    #[test]
    fn test_parse_copilot_cli_per_record_agent_id_wins_over_trace_agent() {
        // A trace's invoke_agent span names the default agent, but a later chat
        // record carries its OWN gen_ai.agent.id for a sub-agent. Per-record
        // attribution must win so the sub-agent's tokens are not mis-attributed
        // to the trace's first (default) agent.
        let content = r#"{"type":"span","traceId":"trace-sub","spanId":"invoke-sub","name":"invoke_agent","endTime":[1775934260,0],"attributes":{"gen_ai.operation.name":"invoke_agent","gen_ai.provider.name":"github","gen_ai.conversation.id":"conv-sub","gen_ai.request.model":"claude-sonnet-4.6","gen_ai.agent.id":"github.copilot.default"}}
{"type":"span","traceId":"trace-sub","spanId":"chat-sub","name":"chat claude-sonnet-4.6","endTime":[1775934264,967317833],"attributes":{"gen_ai.operation.name":"chat","gen_ai.provider.name":"github","gen_ai.request.model":"claude-sonnet-4.6","gen_ai.response.model":"claude-sonnet-4.6","gen_ai.conversation.id":"conv-sub","gen_ai.agent.id":"github.copilot.reviewer","gen_ai.usage.input_tokens":5000,"gen_ai.usage.output_tokens":100}}"#;
        let file = create_test_file(content);

        let messages = parse_copilot_file(file.path());

        assert_eq!(messages.len(), 1);
        assert_eq!(
            messages[0].agent.as_deref(),
            Some("github.copilot.reviewer")
        );
    }

    #[test]
    fn test_parse_copilot_cli_trace_agent_prefers_invoke_agent_over_child_span() {
        // OTel export order is not guaranteed. A child chat span that carries
        // its own gen_ai.agent.id (a sub-agent turn) can be exported BEFORE the
        // parent invoke_agent span. The trace-level fallback agent must still
        // resolve to the invoke_agent span's default rather than whichever agent
        // id appears first in the trace, so a later agentless turn inherits the
        // trace default instead of the sub-agent that happened to export first.
        let content = r#"{"type":"span","traceId":"trace-order","spanId":"chat-sub","name":"chat claude-sonnet-4.6","endTime":[1775934261,0],"attributes":{"gen_ai.operation.name":"chat","gen_ai.provider.name":"github","gen_ai.request.model":"claude-sonnet-4.6","gen_ai.response.model":"claude-sonnet-4.6","gen_ai.response.id":"resp-sub","gen_ai.agent.id":"github.copilot.reviewer","gen_ai.usage.input_tokens":100,"gen_ai.usage.output_tokens":10}}
{"type":"span","traceId":"trace-order","spanId":"invoke-1","name":"invoke_agent","endTime":[1775934260,0],"attributes":{"gen_ai.operation.name":"invoke_agent","gen_ai.provider.name":"github","gen_ai.request.model":"claude-sonnet-4.6","gen_ai.agent.id":"github.copilot.default"}}
{"type":"span","traceId":"trace-order","spanId":"chat-plain","name":"chat gpt-5.4-mini","endTime":[1775934264,967317833],"attributes":{"gen_ai.operation.name":"chat","gen_ai.provider.name":"github","gen_ai.request.model":"gpt-5.4-mini","gen_ai.response.model":"gpt-5.4-mini","gen_ai.response.id":"resp-plain","gen_ai.usage.input_tokens":200,"gen_ai.usage.output_tokens":20}}"#;
        let file = create_test_file(content);

        let messages = parse_copilot_file(file.path());

        // The child sub-agent turn keeps its own agent id (per-record wins).
        let sub = messages
            .iter()
            .find(|message| message.model_id == "claude-sonnet-4.6")
            .unwrap();
        assert_eq!(sub.agent.as_deref(), Some("github.copilot.reviewer"));
        // The agentless turn inherits the invoke_agent default, not the
        // sub-agent that happened to export first.
        let plain = messages
            .iter()
            .find(|message| message.model_id == "gpt-5.4-mini")
            .unwrap();
        assert_eq!(plain.agent.as_deref(), Some("github.copilot.default"));
    }

    #[test]
    fn test_parse_copilot_cli_trace_agent_prefers_root_invoke_agent_over_nested() {
        // A trace can contain several invoke_agent spans: the top-level agent
        // invocation plus a NESTED invoke_agent when the main agent launches a
        // task/sub-agent via a tool call. The nested invoke's parent chain runs
        // execute_tool -> root invoke_agent, so it must NOT become the trace
        // fallback. The nested invoke and its sub-agent chat are exported BEFORE
        // the root invoke_agent (OTel export order is not guaranteed), which is
        // exactly the case a first-invoke-wins lock would mis-attribute.
        let content = r#"{"type":"span","traceId":"trace-nested","spanId":"invoke-sub","parentSpanId":"tool-task","name":"invoke_agent","endTime":[1775934261,0],"attributes":{"gen_ai.operation.name":"invoke_agent","gen_ai.provider.name":"github","gen_ai.request.model":"claude-sonnet-4.6","gen_ai.agent.id":"github.copilot.subagent"}}
{"type":"span","traceId":"trace-nested","spanId":"chat-sub","parentSpanId":"invoke-sub","name":"chat claude-sonnet-4.6","endTime":[1775934262,0],"attributes":{"gen_ai.operation.name":"chat","gen_ai.provider.name":"github","gen_ai.request.model":"claude-sonnet-4.6","gen_ai.response.model":"claude-sonnet-4.6","gen_ai.response.id":"resp-sub","gen_ai.agent.id":"github.copilot.subagent","gen_ai.usage.input_tokens":100,"gen_ai.usage.output_tokens":10}}
{"type":"span","traceId":"trace-nested","spanId":"tool-task","parentSpanId":"invoke-root","name":"execute_tool task","endTime":[1775934263,0],"attributes":{"gen_ai.operation.name":"execute_tool","gen_ai.tool.name":"task"}}
{"type":"span","traceId":"trace-nested","spanId":"invoke-root","name":"invoke_agent","endTime":[1775934260,0],"attributes":{"gen_ai.operation.name":"invoke_agent","gen_ai.provider.name":"github","gen_ai.request.model":"claude-sonnet-4.6","gen_ai.agent.id":"github.copilot.default"}}
{"type":"span","traceId":"trace-nested","spanId":"chat-plain","parentSpanId":"invoke-root","name":"chat gpt-5.4-mini","endTime":[1775934264,967317833],"attributes":{"gen_ai.operation.name":"chat","gen_ai.provider.name":"github","gen_ai.request.model":"gpt-5.4-mini","gen_ai.response.model":"gpt-5.4-mini","gen_ai.response.id":"resp-plain","gen_ai.usage.input_tokens":200,"gen_ai.usage.output_tokens":20}}"#;
        let file = create_test_file(content);

        let messages = parse_copilot_file(file.path());

        // The sub-agent chat keeps its own agent id (per-record wins).
        let sub = messages
            .iter()
            .find(|message| message.model_id == "claude-sonnet-4.6")
            .unwrap();
        assert_eq!(sub.agent.as_deref(), Some("github.copilot.subagent"));
        // The agentless turn inherits the ROOT invoke_agent default, not the
        // nested sub-agent invoke that exported first.
        let plain = messages
            .iter()
            .find(|message| message.model_id == "gpt-5.4-mini")
            .unwrap();
        assert_eq!(plain.agent.as_deref(), Some("github.copilot.default"));
    }

    #[test]
    fn test_parse_copilot_cli_trace_agent_single_invoke_agent_unchanged() {
        // The common single-invoke_agent trace (no nesting) is unaffected by the
        // root-preference logic: the one invoke_agent span is trivially the root,
        // so its agent id still propagates to an agentless chat turn.
        let content = r#"{"type":"span","traceId":"trace-single","spanId":"invoke-1","name":"invoke_agent","endTime":[1775934260,0],"attributes":{"gen_ai.operation.name":"invoke_agent","gen_ai.provider.name":"github","gen_ai.request.model":"claude-sonnet-4.6","gen_ai.agent.id":"github.copilot.default"}}
{"type":"span","traceId":"trace-single","spanId":"chat-1","parentSpanId":"invoke-1","name":"chat gpt-5.4-mini","endTime":[1775934264,967317833],"attributes":{"gen_ai.operation.name":"chat","gen_ai.provider.name":"github","gen_ai.request.model":"gpt-5.4-mini","gen_ai.response.model":"gpt-5.4-mini","gen_ai.response.id":"resp-single","gen_ai.usage.input_tokens":50,"gen_ai.usage.output_tokens":8}}"#;
        let file = create_test_file(content);

        let messages = parse_copilot_file(file.path());

        let plain = messages
            .iter()
            .find(|message| message.model_id == "gpt-5.4-mini")
            .unwrap();
        assert_eq!(plain.agent.as_deref(), Some("github.copilot.default"));
    }

    #[test]
    fn test_parse_copilot_cli_trace_agent_links_through_attribute_less_intermediary() {
        let content = r#"{"type":"span","traceId":"trace-attrless","spanId":"invoke-sub","parentSpanId":"tool-task","name":"invoke_agent","endTime":[1775934261,0],"attributes":{"gen_ai.operation.name":"invoke_agent","gen_ai.request.model":"claude-sonnet-4.6","gen_ai.agent.id":"github.copilot.subagent"}}
{"type":"span","traceId":"trace-attrless","spanId":"chat-sub","parentSpanId":"invoke-sub","name":"chat claude-sonnet-4.6","endTime":[1775934262,0],"attributes":{"gen_ai.operation.name":"chat","gen_ai.request.model":"claude-sonnet-4.6","gen_ai.response.model":"claude-sonnet-4.6","gen_ai.response.id":"resp-sub","gen_ai.agent.id":"github.copilot.subagent","gen_ai.usage.input_tokens":100,"gen_ai.usage.output_tokens":10}}
{"type":"span","traceId":"trace-attrless","spanId":"tool-task","parentSpanId":"invoke-root","name":"execute_tool task"}
{"type":"span","traceId":"trace-attrless","spanId":"invoke-root","name":"invoke_agent","endTime":[1775934260,0],"attributes":{"gen_ai.operation.name":"invoke_agent","gen_ai.request.model":"claude-sonnet-4.6","gen_ai.agent.id":"github.copilot.default"}}
{"type":"span","traceId":"trace-attrless","spanId":"chat-plain","parentSpanId":"invoke-root","name":"chat gpt-5.4-mini","endTime":[1775934264,0],"attributes":{"gen_ai.operation.name":"chat","gen_ai.request.model":"gpt-5.4-mini","gen_ai.response.model":"gpt-5.4-mini","gen_ai.response.id":"resp-plain","gen_ai.usage.input_tokens":200,"gen_ai.usage.output_tokens":20}}"#;
        let file = create_test_file(content);

        let messages = parse_copilot_file(file.path());

        let sub = messages
            .iter()
            .find(|message| message.model_id == "claude-sonnet-4.6")
            .unwrap();
        assert_eq!(sub.agent.as_deref(), Some("github.copilot.subagent"));

        let plain = messages
            .iter()
            .find(|message| message.model_id == "gpt-5.4-mini")
            .unwrap();
        assert_eq!(plain.agent.as_deref(), Some("github.copilot.default"));
    }

    #[test]
    fn test_parse_copilot_cli_trace_agent_scopes_reused_span_ids_per_trace() {
        let content = r#"{"type":"span","traceId":"trace-scope-a","spanId":"invoke-nested-a","parentSpanId":"tool-a","name":"invoke_agent","endTime":[1775934261,0],"attributes":{"gen_ai.operation.name":"invoke_agent","gen_ai.request.model":"claude-sonnet-4.6","gen_ai.agent.id":"github.copilot.subagent-a"}}
{"type":"span","traceId":"trace-scope-a","spanId":"tool-a","parentSpanId":"invoke-shared","name":"execute_tool task","endTime":[1775934262,0],"attributes":{"gen_ai.operation.name":"execute_tool","gen_ai.tool.name":"task"}}
{"type":"span","traceId":"trace-scope-a","spanId":"invoke-shared","name":"invoke_agent","endTime":[1775934260,0],"attributes":{"gen_ai.operation.name":"invoke_agent","gen_ai.request.model":"claude-sonnet-4.6","gen_ai.agent.id":"github.copilot.root-a"}}
{"type":"span","traceId":"trace-scope-a","spanId":"chat-a","parentSpanId":"invoke-shared","name":"chat gpt-5.4-mini","endTime":[1775934264,0],"attributes":{"gen_ai.operation.name":"chat","gen_ai.request.model":"gpt-5.4-mini","gen_ai.response.model":"gpt-5.4-mini","gen_ai.response.id":"resp-a","gen_ai.usage.input_tokens":200,"gen_ai.usage.output_tokens":20}}
{"type":"span","traceId":"trace-scope-b","spanId":"invoke-outer-b","name":"invoke_agent","endTime":[1775934260,0],"attributes":{"gen_ai.operation.name":"invoke_agent","gen_ai.request.model":"claude-sonnet-4.6","gen_ai.agent.id":"github.copilot.root-b"}}
{"type":"span","traceId":"trace-scope-b","spanId":"invoke-shared","parentSpanId":"invoke-outer-b","name":"invoke_agent","endTime":[1775934261,0],"attributes":{"gen_ai.operation.name":"invoke_agent","gen_ai.request.model":"claude-sonnet-4.6","gen_ai.agent.id":"github.copilot.subagent-b"}}
{"type":"span","traceId":"trace-scope-b","spanId":"chat-b","parentSpanId":"invoke-outer-b","name":"chat gpt-5.4-mini","endTime":[1775934264,0],"attributes":{"gen_ai.operation.name":"chat","gen_ai.request.model":"gpt-5.4-mini","gen_ai.response.model":"gpt-5.4-mini","gen_ai.response.id":"resp-b","gen_ai.usage.input_tokens":300,"gen_ai.usage.output_tokens":30}}"#;
        let file = create_test_file(content);

        let messages = parse_copilot_file(file.path());

        let chat_a = messages
            .iter()
            .find(|message| message.dedup_key.as_deref() == Some("trace-scope-a:chat-a"))
            .unwrap();
        assert_eq!(chat_a.agent.as_deref(), Some("github.copilot.root-a"));

        let chat_b = messages
            .iter()
            .find(|message| message.dedup_key.as_deref() == Some("trace-scope-b:chat-b"))
            .unwrap();
        assert_eq!(chat_b.agent.as_deref(), Some("github.copilot.root-b"));
    }

    #[test]
    fn test_parse_copilot_cli_underscore_cache_write_attribute() {
        // Copilot CLI may emit the cache-write bucket with the fully
        // underscored key gen_ai.usage.cache_write_input_tokens (a sibling of
        // the documented cache_read_input_tokens variant). It must map to the
        // cache_write token bucket.
        let content = r#"{"type":"span","traceId":"trace-cw","spanId":"span-cw","name":"chat claude-sonnet-4.6","endTime":[1775934264,967317833],"resource":{"attributes":{"service.name":"github-copilot"}},"attributes":{"gen_ai.operation.name":"chat","gen_ai.provider.name":"github","gen_ai.request.model":"claude-sonnet-4.6","gen_ai.usage.input_tokens":21884,"gen_ai.usage.output_tokens":80,"gen_ai.usage.cache_write_input_tokens":21881}}"#;
        let file = create_test_file(content);

        let messages = parse_copilot_file(file.path());

        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].tokens.cache_write, 21881);
        assert_eq!(messages[0].tokens.cache_read, 0);
    }

    #[test]
    fn test_parse_copilot_cli_no_agent_when_invoke_agent_absent() {
        let content = r#"{"type":"span","traceId":"trace-noagent","spanId":"chat-1","name":"chat claude-sonnet-4.6","endTime":[1775934264,967317833],"attributes":{"gen_ai.operation.name":"chat","gen_ai.provider.name":"github","gen_ai.request.model":"claude-sonnet-4.6","gen_ai.response.model":"claude-sonnet-4.6","gen_ai.conversation.id":"conv-noagent","gen_ai.usage.input_tokens":1000,"gen_ai.usage.output_tokens":50}}"#;
        let file = create_test_file(content);

        let messages = parse_copilot_file(file.path());

        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].agent, None);
    }

    #[test]
    fn test_parse_copilot_vscode_chat_span_without_type() {
        let content = r#"{"resource":{"attributes":{"service.name":"copilot-chat"}},"instrumentationScope":{"name":"copilot-chat","version":"0.44.0"},"traceId":"trace-vscode","spanId":"span-vscode","name":"chat claude-sonnet-4.5","kind":2,"endTime":[1775934264,967317833],"attributes":{"gen_ai.operation.name":"chat","gen_ai.provider.name":"github","gen_ai.request.model":"claude-sonnet-4.5","gen_ai.response.model":"claude-sonnet-4.5","gen_ai.conversation.id":"conv-vscode","gen_ai.usage.input_tokens":1000,"gen_ai.usage.output_tokens":50,"gen_ai.usage.cache_read.input_tokens":200,"gen_ai.usage.cache_creation.input_tokens":75,"gen_ai.usage.reasoning_tokens":12}}"#;
        let file = create_test_file(content);

        let messages = parse_copilot_file(file.path());

        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].model_id, "claude-sonnet-4.5");
        assert_eq!(messages[0].provider_id, "anthropic");
        assert_eq!(messages[0].session_id, "conv-vscode");
        assert_eq!(messages[0].tokens.input, 800);
        assert_eq!(messages[0].tokens.output, 50);
        assert_eq!(messages[0].tokens.cache_read, 200);
        assert_eq!(messages[0].tokens.cache_write, 75);
        assert_eq!(messages[0].tokens.reasoning, 12);
        assert_eq!(
            messages[0].dedup_key.as_deref(),
            Some("trace-vscode:span-vscode")
        );
    }

    #[test]
    fn test_parse_copilot_vscode_inference_log_when_span_is_unavailable() {
        let content = r#"{"hrTime":[1775934264,967317833],"spanContext":{"traceId":"trace-log","spanId":"span-log","traceFlags":1},"instrumentationScope":{"name":"copilot-chat","version":"0.44.0"},"attributes":{"event.name":"gen_ai.client.inference.operation.details","gen_ai.operation.name":"chat","gen_ai.request.model":"gpt-5.4-mini","gen_ai.response.model":"gpt-5.4-mini","gen_ai.response.id":"response-log","gen_ai.usage.input_tokens":42,"gen_ai.usage.output_tokens":7},"_body":"GenAI inference: gpt-5.4-mini"}"#;
        let file = create_test_file(content);

        let messages = parse_copilot_file(file.path());

        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].model_id, "gpt-5.4-mini");
        assert_eq!(messages[0].session_id, "response-log");
        assert_eq!(messages[0].tokens.input, 42);
        assert_eq!(messages[0].tokens.output, 7);
        assert_eq!(messages[0].timestamp, 1_775_934_264_967);
        assert_eq!(
            messages[0].dedup_key.as_deref(),
            Some("log:trace-log:span-log")
        );
    }

    #[test]
    fn test_parse_copilot_prefers_chat_spans_over_agent_summary() {
        let content = r#"{"traceId":"trace-dupe","spanId":"agent-1","name":"invoke_agent GitHub Copilot Chat","endTime":[1775934270,0],"attributes":{"gen_ai.operation.name":"invoke_agent","gen_ai.response.model":"gpt-5.4-mini","gen_ai.conversation.id":"conv-dupe","gen_ai.usage.input_tokens":100,"gen_ai.usage.output_tokens":30}}
{"traceId":"trace-dupe","spanId":"chat-1","name":"chat gpt-5.4-mini","endTime":[1775934264,967317833],"attributes":{"gen_ai.operation.name":"chat","gen_ai.response.model":"gpt-5.4-mini","gen_ai.conversation.id":"conv-dupe","gen_ai.usage.input_tokens":60,"gen_ai.usage.output_tokens":10}}"#;
        let file = create_test_file(content);

        let messages = parse_copilot_file(file.path());

        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].dedup_key.as_deref(), Some("trace-dupe:chat-1"));
        assert_eq!(messages[0].tokens.input, 60);
        assert_eq!(messages[0].tokens.output, 10);
    }

    #[test]
    fn test_parse_copilot_agent_turn_log_uses_trace_context_as_last_resort() {
        let content = r#"{"hrTime":[1775934260,0],"spanContext":{"traceId":"trace-turn","spanId":"session-log","traceFlags":1},"attributes":{"event.name":"copilot_chat.session.start","session.id":"conv-turn","gen_ai.request.model":"claude-sonnet-4.5"},"_body":"copilot_chat.session.start"}
{"hrTime":[1775934264,967317833],"spanContext":{"traceId":"trace-turn","spanId":"turn-log","traceFlags":1},"attributes":{"event.name":"copilot_chat.agent.turn","turn.index":3,"gen_ai.usage.input_tokens":120,"gen_ai.usage.output_tokens":9},"_body":"copilot_chat.agent.turn: 3"}"#;
        let file = create_test_file(content);

        let messages = parse_copilot_file(file.path());

        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].model_id, "claude-sonnet-4.5");
        assert_eq!(messages[0].session_id, "conv-turn");
        assert_eq!(messages[0].tokens.input, 120);
        assert_eq!(messages[0].tokens.output, 9);
        assert_eq!(
            messages[0].dedup_key.as_deref(),
            Some("agent-turn:trace-turn:3")
        );
    }

    #[test]
    fn test_parse_copilot_prefers_chat_span_over_agent_turn_in_same_trace() {
        let content = r#"{"type":"span","traceId":"trace-mix","spanId":"chat-mix","name":"chat gpt-5.4-mini","endTime":[1775934264,967317833],"attributes":{"gen_ai.operation.name":"chat","gen_ai.response.model":"gpt-5.4-mini","gen_ai.conversation.id":"conv-mix","gen_ai.usage.input_tokens":50,"gen_ai.usage.output_tokens":8}}
{"hrTime":[1775934265,0],"spanContext":{"traceId":"trace-mix","spanId":"turn-mix","traceFlags":1},"attributes":{"event.name":"copilot_chat.agent.turn","turn.index":1,"gen_ai.usage.input_tokens":50,"gen_ai.usage.output_tokens":8},"_body":"copilot_chat.agent.turn: 1"}"#;
        let file = create_test_file(content);

        let messages = parse_copilot_file(file.path());

        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].dedup_key.as_deref(), Some("trace-mix:chat-mix"));
        assert_eq!(messages[0].tokens.input, 50);
        assert_eq!(messages[0].tokens.output, 8);
    }

    #[test]
    fn test_parse_copilot_traceless_records_do_not_cross_suppress() {
        // Two traceless records describing distinct OTel responses must both
        // emit even when they share a coarse session attribute (here
        // gen_ai.conversation.id, which spans an entire chat). Cross-source
        // suppression must key on the per-response identifier
        // (gen_ai.response.id), not on chat-wide session attributes.
        let content = r#"{"type":"span","spanId":"chat-traceless","name":"chat gpt-5.4-mini","endTime":[1775934260,0],"attributes":{"gen_ai.operation.name":"chat","gen_ai.response.model":"gpt-5.4-mini","gen_ai.conversation.id":"conv-shared","gen_ai.response.id":"resp-A","gen_ai.usage.input_tokens":11,"gen_ai.usage.output_tokens":3}}
{"hrTime":[1775934262,0],"attributes":{"event.name":"gen_ai.client.inference.operation.details","gen_ai.request.model":"gpt-5.4-mini","gen_ai.response.model":"gpt-5.4-mini","gen_ai.conversation.id":"conv-shared","gen_ai.response.id":"resp-B","gen_ai.usage.input_tokens":22,"gen_ai.usage.output_tokens":4},"_body":"GenAI inference: gpt-5.4-mini"}"#;
        let file = create_test_file(content);

        let messages = parse_copilot_file(file.path());

        assert_eq!(messages.len(), 2);
        let total_input: i64 = messages.iter().map(|m| m.tokens.input).sum();
        let total_output: i64 = messages.iter().map(|m| m.tokens.output).sum();
        assert_eq!(total_input, 33);
        assert_eq!(total_output, 7);
    }

    #[test]
    fn test_parse_copilot_agent_turn_log_without_turn_index_uses_line_index() {
        // Two agent-turn records in the same trace with no turn.index attribute
        // must produce distinct dedup keys (no `0` sentinel collision).
        let content = r#"{"hrTime":[1775934260,0],"spanContext":{"traceId":"trace-noidx","spanId":"turn-a","traceFlags":1},"attributes":{"event.name":"copilot_chat.agent.turn","gen_ai.request.model":"gpt-5.4-mini","gen_ai.usage.input_tokens":10,"gen_ai.usage.output_tokens":2},"_body":"copilot_chat.agent.turn"}
{"hrTime":[1775934261,0],"spanContext":{"traceId":"trace-noidx","spanId":"turn-b","traceFlags":1},"attributes":{"event.name":"copilot_chat.agent.turn","gen_ai.request.model":"gpt-5.4-mini","gen_ai.usage.input_tokens":11,"gen_ai.usage.output_tokens":3},"_body":"copilot_chat.agent.turn"}"#;
        let file = create_test_file(content);

        let messages = parse_copilot_file(file.path());

        assert_eq!(messages.len(), 2);
        let mut keys: Vec<String> = messages
            .iter()
            .filter_map(|m| m.dedup_key.clone())
            .collect();
        keys.sort();
        assert_eq!(keys.len(), 2);
        assert_ne!(keys[0], keys[1], "dedup keys must be unique: {keys:?}");
        for key in &keys {
            assert!(
                key.starts_with(&format!(
                    "file:{}:agent-turn:trace-noidx:idx-",
                    file_scope(file.path())
                )),
                "expected line-index fallback shape in {key}",
            );
        }
    }

    #[test]
    fn test_parse_copilot_inference_log_uses_time_unix_nano_timestamp() {
        let content = r#"{"timeUnixNano":1775934264967317833,"spanContext":{"traceId":"trace-nano","spanId":"span-nano","traceFlags":1},"attributes":{"event.name":"gen_ai.client.inference.operation.details","gen_ai.response.model":"gpt-5.4-mini","gen_ai.response.id":"resp-nano","gen_ai.usage.input_tokens":5,"gen_ai.usage.output_tokens":2},"_body":"GenAI inference: gpt-5.4-mini"}"#;
        let file = create_test_file(content);

        let messages = parse_copilot_file(file.path());

        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].timestamp, 1_775_934_264_967);
    }

    #[test]
    fn test_parse_copilot_agent_turn_log_uses_scalar_timestamp() {
        let content = r#"{"timestamp":1775934264967,"spanContext":{"traceId":"trace-ts","spanId":"turn-ts","traceFlags":1},"attributes":{"event.name":"copilot_chat.agent.turn","turn.index":2,"gen_ai.request.model":"gpt-5.4-mini","gen_ai.usage.input_tokens":7,"gen_ai.usage.output_tokens":1},"_body":"copilot_chat.agent.turn: 2"}"#;
        let file = create_test_file(content);

        let messages = parse_copilot_file(file.path());

        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].timestamp, 1_775_934_264_967);
    }

    #[test]
    fn test_parse_copilot_mixed_trace_double_count_suppressed_via_response_id() {
        // Mixed-trace gap: a traceless chat span and a traced inference log
        // describe the same OTel response (same gen_ai.response.id). With no
        // shared trace_id, the response-id key is what links them; only the
        // higher-priority chat span should emit.
        let content = r#"{"type":"span","spanId":"chat-mixed","name":"chat gpt-5.4-mini","endTime":[1775934260,0],"attributes":{"gen_ai.operation.name":"chat","gen_ai.response.model":"gpt-5.4-mini","gen_ai.conversation.id":"conv-mixed","gen_ai.response.id":"resp-mixed","gen_ai.usage.input_tokens":40,"gen_ai.usage.output_tokens":7}}
{"hrTime":[1775934261,0],"spanContext":{"traceId":"trace-mixed-inf","spanId":"inf-mixed","traceFlags":1},"attributes":{"event.name":"gen_ai.client.inference.operation.details","gen_ai.request.model":"gpt-5.4-mini","gen_ai.response.model":"gpt-5.4-mini","gen_ai.response.id":"resp-mixed","gen_ai.usage.input_tokens":40,"gen_ai.usage.output_tokens":7},"_body":"GenAI inference: gpt-5.4-mini"}"#;
        let file = create_test_file(content);

        let messages = parse_copilot_file(file.path());

        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].session_id, "conv-mixed");
        assert_eq!(messages[0].tokens.input, 40);
        assert_eq!(messages[0].tokens.output, 7);
    }

    #[test]
    fn test_parse_copilot_traced_chat_suppresses_traceless_inference_via_response_id() {
        // Inverse of the mixed-trace gap: a traced chat span suppresses a
        // traceless inference log via shared gen_ai.response.id, even though
        // the log carries no trace_id to link it through.
        let content = r#"{"type":"span","traceId":"trace-chat-inv","spanId":"chat-inv","name":"chat gpt-5.4-mini","endTime":[1775934260,0],"attributes":{"gen_ai.operation.name":"chat","gen_ai.response.model":"gpt-5.4-mini","gen_ai.conversation.id":"conv-inv","gen_ai.response.id":"resp-inv","gen_ai.usage.input_tokens":33,"gen_ai.usage.output_tokens":5}}
{"hrTime":[1775934261,0],"attributes":{"event.name":"gen_ai.client.inference.operation.details","gen_ai.request.model":"gpt-5.4-mini","gen_ai.response.model":"gpt-5.4-mini","gen_ai.response.id":"resp-inv","gen_ai.usage.input_tokens":33,"gen_ai.usage.output_tokens":5},"_body":"GenAI inference: gpt-5.4-mini"}"#;
        let file = create_test_file(content);

        let messages = parse_copilot_file(file.path());

        assert_eq!(messages.len(), 1);
        assert_eq!(
            messages[0].dedup_key.as_deref(),
            Some("trace-chat-inv:chat-inv"),
        );
        assert_eq!(messages[0].tokens.input, 33);
        assert_eq!(messages[0].tokens.output, 5);
    }

    #[test]
    fn test_parse_copilot_inference_log_negative_time_unix_nano_falls_back() {
        // Malformed `timeUnixNano` must not produce a negative timestamp; the
        // parser should fall through to the next available timestamp source
        // (here, the file modified time, which is non-negative).
        let content = r#"{"timeUnixNano":-1,"spanContext":{"traceId":"trace-bad","spanId":"span-bad","traceFlags":1},"attributes":{"event.name":"gen_ai.client.inference.operation.details","gen_ai.response.model":"gpt-5.4-mini","gen_ai.response.id":"resp-bad","gen_ai.usage.input_tokens":5,"gen_ai.usage.output_tokens":2},"_body":"GenAI inference: gpt-5.4-mini"}"#;
        let file = create_test_file(content);

        let messages = parse_copilot_file(file.path());

        assert_eq!(messages.len(), 1);
        assert!(
            messages[0].timestamp >= 0,
            "negative timeUnixNano should not leak into output, got {}",
            messages[0].timestamp,
        );
    }

    #[test]
    fn test_parse_copilot_interleaved_multi_trace_suppression_is_per_trace() {
        // Two traces interleaved on the wire. Source-priority suppression must
        // be scoped per-trace; both invoke_agent records should be dropped in
        // favor of their own trace's chat span, regardless of line order.
        let content = r#"{"type":"span","traceId":"trace-A","spanId":"agent-A","name":"invoke_agent","endTime":[1775934260,0],"attributes":{"gen_ai.operation.name":"invoke_agent","gen_ai.response.model":"gpt-5.4-mini","gen_ai.conversation.id":"conv-A","gen_ai.usage.input_tokens":100,"gen_ai.usage.output_tokens":30}}
{"type":"span","traceId":"trace-B","spanId":"chat-B","name":"chat gpt-5.4-mini","endTime":[1775934261,0],"attributes":{"gen_ai.operation.name":"chat","gen_ai.response.model":"gpt-5.4-mini","gen_ai.conversation.id":"conv-B","gen_ai.usage.input_tokens":50,"gen_ai.usage.output_tokens":8}}
{"type":"span","traceId":"trace-A","spanId":"chat-A","name":"chat gpt-5.4-mini","endTime":[1775934262,0],"attributes":{"gen_ai.operation.name":"chat","gen_ai.response.model":"gpt-5.4-mini","gen_ai.conversation.id":"conv-A","gen_ai.usage.input_tokens":40,"gen_ai.usage.output_tokens":6}}
{"type":"span","traceId":"trace-B","spanId":"agent-B","name":"invoke_agent","endTime":[1775934263,0],"attributes":{"gen_ai.operation.name":"invoke_agent","gen_ai.response.model":"gpt-5.4-mini","gen_ai.conversation.id":"conv-B","gen_ai.usage.input_tokens":80,"gen_ai.usage.output_tokens":20}}"#;
        let file = create_test_file(content);

        let messages = parse_copilot_file(file.path());

        assert_eq!(messages.len(), 2);
        let mut keys: Vec<String> = messages
            .iter()
            .filter_map(|m| m.dedup_key.clone())
            .collect();
        keys.sort();
        assert_eq!(
            keys,
            vec!["trace-A:chat-A".to_string(), "trace-B:chat-B".to_string()],
        );
    }

    #[test]
    fn test_parse_copilot_agent_turn_log_with_top_level_trace_id() {
        // Some VS Code variants emit `traceId` at the top level rather than
        // nested inside `spanContext`. The agent-turn classifier should still
        // resolve the trace and produce a stable per-turn dedup key.
        let content = r#"{"hrTime":[1775934264,0],"traceId":"trace-toplevel","spanId":"turn-toplevel","attributes":{"event.name":"copilot_chat.agent.turn","turn.index":5,"gen_ai.request.model":"claude-sonnet-4.5","gen_ai.usage.input_tokens":15,"gen_ai.usage.output_tokens":4},"_body":"copilot_chat.agent.turn: 5"}"#;
        let file = create_test_file(content);

        let messages = parse_copilot_file(file.path());

        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].model_id, "claude-sonnet-4.5");
        assert_eq!(
            messages[0].dedup_key.as_deref(),
            Some("agent-turn:trace-toplevel:5"),
        );
    }

    #[test]
    fn test_parse_copilot_traced_span_does_not_suppress_traceless_record_with_colliding_session() {
        // A traced chat span has trace_id "T-collide". A separate traceless
        // inference log uses "T-collide" as its session-fallback (gen_ai.response.id).
        // The traceless record must NOT be suppressed by the traced chat span's
        // context_key, because they are unrelated events. Both should emit.
        let content = r#"{"type":"span","traceId":"T-collide","spanId":"chat-traced","name":"chat gpt-5.4-mini","endTime":[1775934260,0],"attributes":{"gen_ai.operation.name":"chat","gen_ai.response.model":"gpt-5.4-mini","gen_ai.usage.input_tokens":10,"gen_ai.usage.output_tokens":2}}
{"hrTime":[1775934261,0],"attributes":{"event.name":"gen_ai.client.inference.operation.details","gen_ai.request.model":"gpt-5.4-mini","gen_ai.response.model":"gpt-5.4-mini","gen_ai.response.id":"T-collide","gen_ai.usage.input_tokens":20,"gen_ai.usage.output_tokens":3},"_body":"GenAI inference: gpt-5.4-mini"}"#;
        let file = create_test_file(content);

        let messages = parse_copilot_file(file.path());

        assert_eq!(messages.len(), 2);
        let total_input: i64 = messages.iter().map(|m| m.tokens.input).sum();
        let total_output: i64 = messages.iter().map(|m| m.tokens.output).sum();
        assert_eq!(total_input, 30);
        assert_eq!(total_output, 5);
    }

    #[test]
    fn test_parse_copilot_trace_context_prefers_session_id_over_response_id() {
        let content = r#"{"hrTime":[1775934260,0],"spanContext":{"traceId":"trace-session-upgrade","spanId":"response-log","traceFlags":1},"attributes":{"event.name":"gen_ai.client.inference.operation.details","gen_ai.response.id":"response-scoped-id","gen_ai.request.model":"claude-sonnet-4.5"},"_body":"GenAI inference: claude-sonnet-4.5"}
{"hrTime":[1775934261,0],"spanContext":{"traceId":"trace-session-upgrade","spanId":"session-log","traceFlags":1},"attributes":{"event.name":"copilot_chat.session.start","session.id":"durable-session-id"},"_body":"copilot_chat.session.start"}
{"hrTime":[1775934264,967317833],"spanContext":{"traceId":"trace-session-upgrade","spanId":"turn-log","traceFlags":1},"attributes":{"event.name":"copilot_chat.agent.turn","turn.index":4,"gen_ai.usage.input_tokens":120,"gen_ai.usage.output_tokens":9},"_body":"copilot_chat.agent.turn: 4"}"#;
        let file = create_test_file(content);

        let messages = parse_copilot_file(file.path());

        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].model_id, "claude-sonnet-4.5");
        assert_eq!(messages[0].session_id, "durable-session-id");
        assert_eq!(messages[0].tokens.input, 120);
        assert_eq!(messages[0].tokens.output, 9);
        assert_eq!(
            messages[0].dedup_key.as_deref(),
            Some("agent-turn:trace-session-upgrade:4")
        );
    }

    #[test]
    fn test_parse_copilot_merges_duplicate_spans_monotonically() {
        let root = r#"{"type":"span","traceId":"trace-merge","spanId":"invoke-root","name":"invoke_agent","startTime":[1775934259,0],"endTime":[1775934269,0],"attributes":{"gen_ai.operation.name":"invoke_agent","gen_ai.response.model":"gpt-5.4-mini","gen_ai.agent.id":"root-agent","gen_ai.usage.input_tokens":999,"gen_ai.usage.output_tokens":999}}"#;
        let first = r#"{"type":"span","traceId":"trace-merge","spanId":"span-merge","parentSpanId":"invoke-root","name":"chat gpt-5.4-mini","startTime":[1775934260,0],"endTime":[1775934263,0],"attributes":{"gen_ai.operation.name":"chat","gen_ai.request.model":"gpt-5.4-mini","gen_ai.response.model":"gpt-5.4-mini","gen_ai.conversation.id":"conv-merge","gen_ai.usage.input_tokens":100,"gen_ai.usage.output_tokens":20,"gen_ai.usage.cache_read.input_tokens":30,"gen_ai.usage.cache_write.input_tokens":40,"gen_ai.usage.reasoning_tokens":50}}"#;
        let second = r#"{"type":"span","traceId":"trace-merge","spanId":"span-merge","parentSpanId":"invoke-root","name":"chat gpt-5.4-mini","startTime":[1775934262,0],"endTime":[1775934268,0],"attributes":{"gen_ai.operation.name":"chat","gen_ai.request.model":"gpt-5.4-mini","gen_ai.response.model":"gpt-5.4-mini","gen_ai.conversation.id":"conv-merge","gen_ai.agent.id":"agent-merge","gen_ai.usage.input_tokens":200,"gen_ai.usage.output_tokens":10,"gen_ai.usage.cache_read.input_tokens":40,"gen_ai.usage.cache_write.input_tokens":20,"gen_ai.usage.reasoning_tokens":60}}"#;
        let forward_file = create_test_file(&format!("{root}\n{first}\n{second}\n"));
        let reverse_file = create_test_file(&format!("{root}\n{second}\n{first}\n"));

        let forward = parse_copilot_file(forward_file.path());
        let reverse = parse_copilot_file(reverse_file.path());

        assert_eq!(forward, reverse);
        assert_eq!(forward.len(), 1);
        let message = &forward[0];
        assert_eq!(message.tokens.input, 160);
        assert_eq!(message.tokens.output, 20);
        assert_eq!(message.tokens.cache_read, 40);
        assert_eq!(message.tokens.cache_write, 40);
        assert_eq!(message.tokens.reasoning, 60);
        assert_eq!(message.timestamp, 1_775_934_260_000);
        assert_eq!(message.duration_ms, Some(8_000));
        assert_eq!(message.agent.as_deref(), Some("agent-merge"));
        assert_eq!(message.dedup_key.as_deref(), Some("trace-merge:span-merge"));
    }

    #[test]
    fn test_parse_copilot_duplicate_uses_end_only_update_for_interval() {
        let content = concat!(
            r#"{"type":"span","traceId":"trace-end-update","spanId":"span-end-update","name":"chat gpt-5.4-mini","startTime":[1775934260,0],"endTime":[1775934261,0],"attributes":{"gen_ai.operation.name":"chat","gen_ai.response.model":"gpt-5.4-mini","gen_ai.usage.input_tokens":100,"gen_ai.usage.output_tokens":10}}"#,
            "\n",
            r#"{"type":"span","traceId":"trace-end-update","spanId":"span-end-update","name":"chat gpt-5.4-mini","endTime":[1775934265,0],"attributes":{"gen_ai.operation.name":"chat","gen_ai.response.model":"gpt-5.4-mini","gen_ai.usage.input_tokens":200,"gen_ai.usage.output_tokens":20}}"#,
        );
        let file = create_test_file(content);

        let messages = parse_copilot_file(file.path());

        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].timestamp, 1_775_934_260_000);
        assert_eq!(messages[0].duration_ms, Some(5_000));
    }

    #[test]
    fn test_parse_copilot_duplicate_end_only_updates_do_not_invent_duration() {
        let first = r#"{"type":"span","traceId":"trace-end-only","spanId":"span-end-only","name":"chat gpt-5.4-mini","endTime":[1775934261,0],"attributes":{"gen_ai.operation.name":"chat","gen_ai.response.model":"gpt-5.4-mini","gen_ai.usage.input_tokens":100,"gen_ai.usage.output_tokens":10}}"#;
        let second = r#"{"type":"span","traceId":"trace-end-only","spanId":"span-end-only","name":"chat gpt-5.4-mini","endTime":[1775934265,0],"attributes":{"gen_ai.operation.name":"chat","gen_ai.response.model":"gpt-5.4-mini","gen_ai.usage.input_tokens":200,"gen_ai.usage.output_tokens":20}}"#;
        let forward_file = create_test_file(&format!("{first}\n{second}\n"));
        let reverse_file = create_test_file(&format!("{second}\n{first}\n"));

        let forward = parse_copilot_file(forward_file.path());
        let reverse = parse_copilot_file(reverse_file.path());

        assert_eq!(forward, reverse);
        assert_eq!(forward.len(), 1);
        assert_eq!(forward[0].timestamp, 1_775_934_261_000);
        assert_eq!(forward[0].duration_ms, None);
    }

    #[test]
    fn test_parse_copilot_duplicate_fallback_timestamp_is_not_interval_start() {
        let content = concat!(
            r#"{"type":"span","traceId":"trace-fallback-time","spanId":"span-fallback-time","name":"chat gpt-5.4-mini","attributes":{"gen_ai.operation.name":"chat","gen_ai.response.model":"gpt-5.4-mini","gen_ai.usage.input_tokens":100,"gen_ai.usage.output_tokens":10}}"#,
            "\n",
            r#"{"type":"span","traceId":"trace-fallback-time","spanId":"span-fallback-time","name":"chat gpt-5.4-mini","endTime":[4102444800,0],"attributes":{"gen_ai.operation.name":"chat","gen_ai.response.model":"gpt-5.4-mini","gen_ai.usage.input_tokens":200,"gen_ai.usage.output_tokens":20}}"#,
        );
        let file = create_test_file(content);

        let messages = parse_copilot_file(file.path());

        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].duration_ms, None);
    }

    #[test]
    fn test_parse_copilot_duplicate_duration_only_fallback_is_not_interval_start() {
        let content = concat!(
            r#"{"type":"span","traceId":"trace-fallback-duration","spanId":"span-fallback-duration","name":"chat gpt-5.4-mini","duration":[1,0],"attributes":{"gen_ai.operation.name":"chat","gen_ai.response.model":"gpt-5.4-mini","gen_ai.usage.input_tokens":100,"gen_ai.usage.output_tokens":10}}"#,
            "\n",
            r#"{"type":"span","traceId":"trace-fallback-duration","spanId":"span-fallback-duration","name":"chat gpt-5.4-mini","endTime":[4102444800,0],"attributes":{"gen_ai.operation.name":"chat","gen_ai.response.model":"gpt-5.4-mini","gen_ai.usage.input_tokens":200,"gen_ai.usage.output_tokens":20}}"#,
        );
        let file = create_test_file(content);

        let messages = parse_copilot_file(file.path());

        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].duration_ms, Some(1_000));
    }

    #[test]
    fn test_parse_copilot_duplicate_keeps_larger_duration_only_update() {
        let interval = r#"{"type":"span","traceId":"trace-duration-update","spanId":"span-duration-update","name":"chat gpt-5.4-mini","startTime":[1775934260,0],"endTime":[1775934261,0],"attributes":{"gen_ai.operation.name":"chat","gen_ai.response.model":"gpt-5.4-mini","gen_ai.usage.input_tokens":100,"gen_ai.usage.output_tokens":10}}"#;
        let duration_only = r#"{"type":"span","traceId":"trace-duration-update","spanId":"span-duration-update","name":"chat gpt-5.4-mini","duration":[5,0],"attributes":{"gen_ai.operation.name":"chat","gen_ai.response.model":"gpt-5.4-mini","gen_ai.usage.input_tokens":200,"gen_ai.usage.output_tokens":20}}"#;
        let forward_file = create_test_file(&format!("{interval}\n{duration_only}\n"));
        let reverse_file = create_test_file(&format!("{duration_only}\n{interval}\n"));

        let forward = parse_copilot_file(forward_file.path());
        let reverse = parse_copilot_file(reverse_file.path());

        assert_eq!(forward, reverse);
        assert_eq!(forward.len(), 1);
        assert_eq!(forward[0].timestamp, 1_775_934_260_000);
        assert_eq!(forward[0].duration_ms, Some(5_000));
    }

    #[test]
    fn test_parse_copilot_duplicate_direct_agents_are_order_independent() {
        let first = r#"{"type":"span","traceId":"trace-agent-merge","spanId":"span-agent-merge","name":"chat gpt-5.4-mini","startTime":[1775934260,0],"attributes":{"gen_ai.operation.name":"chat","gen_ai.response.model":"gpt-5.4-mini","gen_ai.agent.id":"agent-z","gen_ai.usage.input_tokens":100,"gen_ai.usage.output_tokens":10}}"#;
        let second = r#"{"type":"span","traceId":"trace-agent-merge","spanId":"span-agent-merge","name":"chat gpt-5.4-mini","startTime":[1775934260,0],"attributes":{"gen_ai.operation.name":"chat","gen_ai.response.model":"gpt-5.4-mini","gen_ai.agent.id":"agent-a","gen_ai.usage.input_tokens":200,"gen_ai.usage.output_tokens":20}}"#;
        let forward_file = create_test_file(&format!("{first}\n{second}\n"));
        let reverse_file = create_test_file(&format!("{second}\n{first}\n"));

        let forward = parse_copilot_file(forward_file.path());
        let reverse = parse_copilot_file(reverse_file.path());

        assert_eq!(forward, reverse);
        assert_eq!(forward.len(), 1);
        assert_eq!(forward[0].agent.as_deref(), Some("agent-a"));
    }

    #[test]
    fn test_parse_copilot_duplicate_normalizes_merged_cache_read() {
        let content = concat!(
            r#"{"type":"span","traceId":"trace-cache-merge","spanId":"span-cache-merge","name":"chat gpt-5.4-mini","attributes":{"gen_ai.operation.name":"chat","gen_ai.response.model":"gpt-5.4-mini","gen_ai.usage.input_tokens":1000,"gen_ai.usage.output_tokens":10}}"#,
            "\n",
            r#"{"type":"span","traceId":"trace-cache-merge","spanId":"span-cache-merge","name":"chat gpt-5.4-mini","attributes":{"gen_ai.operation.name":"chat","gen_ai.response.model":"gpt-5.4-mini","gen_ai.usage.input_tokens":1000,"gen_ai.usage.output_tokens":10,"gen_ai.usage.cache_read.input_tokens":500}}"#,
        );
        let file = create_test_file(content);

        let messages = parse_copilot_file(file.path());

        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].tokens.input, 500);
        assert_eq!(messages[0].tokens.cache_read, 500);
    }

    #[test]
    fn test_parse_copilot_duplicate_keeps_primary_identity() {
        let content = concat!(
            r#"{"type":"span","traceId":"trace-identity","spanId":"span-identity","name":"chat claude-sonnet-4.5","startTime":[1775934260,0],"attributes":{"gen_ai.operation.name":"chat","gen_ai.request.model":"claude-sonnet-4.5","gen_ai.response.model":"claude-sonnet-4.5","gen_ai.conversation.id":"primary-session","gen_ai.usage.input_tokens":10,"gen_ai.usage.output_tokens":2}}"#,
            "\n",
            r#"{"type":"span","traceId":"trace-identity","spanId":"span-identity","name":"chat gpt-5.4","startTime":[1775934261,0],"attributes":{"gen_ai.operation.name":"chat","gen_ai.request.model":"gpt-5.4","gen_ai.response.model":"gpt-5.4","gen_ai.conversation.id":"duplicate-session","gen_ai.usage.input_tokens":20,"gen_ai.usage.output_tokens":3}}"#,
        );
        let file = create_test_file(content);

        let messages = parse_copilot_file(file.path());

        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].model_id, "claude-sonnet-4.5");
        assert_eq!(messages[0].provider_id, "anthropic");
        assert_eq!(messages[0].session_id, "primary-session");
    }

    #[test]
    fn test_parse_copilot_keeps_different_duplicate_keys() {
        let content = concat!(
            r#"{"type":"span","traceId":"trace-keys","spanId":"span-a","name":"chat gpt-5.4-mini","startTime":[1775934260,0],"attributes":{"gen_ai.operation.name":"chat","gen_ai.response.model":"gpt-5.4-mini","gen_ai.usage.input_tokens":10,"gen_ai.usage.output_tokens":2}}"#,
            "\n",
            r#"{"type":"span","traceId":"trace-keys","spanId":"span-b","name":"chat gpt-5.4-mini","startTime":[1775934261,0],"attributes":{"gen_ai.operation.name":"chat","gen_ai.response.model":"gpt-5.4-mini","gen_ai.usage.input_tokens":20,"gen_ai.usage.output_tokens":3}}"#,
        );
        let file = create_test_file(content);

        let messages = parse_copilot_file(file.path());

        assert_eq!(messages.len(), 2);
        assert!(messages.iter().any(|message| {
            message.dedup_key.as_deref() == Some("trace-keys:span-a") && message.tokens.input == 10
        }));
        assert!(messages.iter().any(|message| {
            message.dedup_key.as_deref() == Some("trace-keys:span-b") && message.tokens.input == 20
        }));
    }

    #[test]
    fn test_parse_copilot_priority_filtered_duplicate_does_not_merge() {
        let content = concat!(
            r#"{"type":"span","traceId":"trace-priority","spanId":"span-priority","name":"chat gpt-5.4-mini","startTime":[1775934260,0],"endTime":[1775934261,0],"attributes":{"gen_ai.operation.name":"chat","gen_ai.response.model":"gpt-5.4-mini","gen_ai.usage.input_tokens":11,"gen_ai.usage.output_tokens":2}}"#,
            "\n",
            r#"{"type":"span","traceId":"trace-priority","spanId":"span-priority","name":"invoke_agent gpt-5.4-mini","startTime":[1775934260,0],"endTime":[1775934269,0],"attributes":{"gen_ai.operation.name":"invoke_agent","gen_ai.response.model":"gpt-5.4-mini","gen_ai.usage.input_tokens":999,"gen_ai.usage.output_tokens":999}}"#,
        );
        let file = create_test_file(content);

        let messages = parse_copilot_file(file.path());

        assert_eq!(messages.len(), 1);
        assert_eq!(
            messages[0].dedup_key.as_deref(),
            Some("trace-priority:span-priority")
        );
        assert_eq!(messages[0].tokens.input, 11);
        assert_eq!(messages[0].tokens.output, 2);
    }

    #[test]
    fn test_merge_copilot_duplicate_recovers_agent_and_keeps_primary_identity() {
        let primary = CopilotUsageCandidate {
            workspace: None,
            source: CopilotUsageSource::ChatSpan,
            trace_id: Some("trace-merge-helper".to_string()),
            response_id: None,
            request_id: None,
            model: "primary-model".to_string(),
            provider_id: "primary-provider".to_string(),
            session_id: "primary-session".to_string(),
            timestamp_ms: 100,
            duration_ms: Some(20),
            start_timestamp_ms: Some(100),
            end_timestamp_ms: Some(120),
            cache_hit_rate_incomplete: false,
            tokens: TokenBreakdown {
                input: 10,
                output: 2,
                cache_read: 30,
                cache_write: 4,
                cache_write_1h: 0,
                reasoning: 5,
            },
            dedup_key: "same-key".to_string(),
            agent: Some("fallback-agent".to_string()),
            agent_is_direct: false,
            context: CopilotContextProvenance {
                model: ContextOrigin::Record,
                session: ContextOrigin::Record,
                agent: ContextOrigin::Missing,
                workspace: None,
            },
        };
        let duplicate = CopilotUsageCandidate {
            workspace: None,
            source: CopilotUsageSource::AgentSummarySpan,
            trace_id: Some("trace-duplicate".to_string()),
            response_id: Some("response-duplicate".to_string()),
            request_id: None,
            model: "duplicate-model".to_string(),
            provider_id: "duplicate-provider".to_string(),
            session_id: "duplicate-session".to_string(),
            timestamp_ms: 90,
            duration_ms: Some(30),
            start_timestamp_ms: Some(90),
            end_timestamp_ms: Some(120),
            cache_hit_rate_incomplete: false,
            tokens: TokenBreakdown {
                input: 20,
                output: 1,
                cache_read: 40,
                cache_write: 8,
                cache_write_1h: 0,
                reasoning: 6,
            },
            dedup_key: "same-key".to_string(),
            agent: Some("recovered-agent".to_string()),
            agent_is_direct: true,
            context: CopilotContextProvenance {
                model: ContextOrigin::Record,
                session: ContextOrigin::Record,
                agent: ContextOrigin::Record,
                workspace: None,
            },
        };

        let merged = merge_duplicate_candidates(vec![primary, duplicate]);

        assert_eq!(merged.len(), 1);
        let candidate = &merged[0];
        assert!(candidate.source == CopilotUsageSource::ChatSpan);
        assert_eq!(candidate.trace_id.as_deref(), Some("trace-merge-helper"));
        assert_eq!(candidate.model, "primary-model");
        assert_eq!(candidate.provider_id, "primary-provider");
        assert_eq!(candidate.session_id, "primary-session");
        assert_eq!(candidate.timestamp_ms, 90);
        assert_eq!(candidate.duration_ms, Some(30));
        assert_eq!(candidate.tokens.input, 20);
        assert_eq!(candidate.tokens.output, 2);
        assert_eq!(candidate.tokens.cache_read, 40);
        assert_eq!(candidate.tokens.cache_write, 8);
        assert_eq!(candidate.tokens.reasoning, 6);
        assert_eq!(candidate.agent.as_deref(), Some("recovered-agent"));
    }

    #[test]
    fn adversarial_zero_span_identity_spans_are_not_collapsed() {
        // W3C/OTel "invalid" ids are all-zeros. Two UNRELATED chat spans that
        // both carry the invalid all-zero traceId/spanId must not be merged
        // into one message: they are distinct requests whose exporter simply
        // had no recording span context. Expected: 2 messages, totals summed.
        let content = concat!(
            r#"{"type":"span","traceId":"00000000000000000000000000000000","spanId":"0000000000000000","name":"chat gpt-5.4-mini","startTime":[1775934260,0],"endTime":[1775934261,0],"attributes":{"gen_ai.operation.name":"chat","gen_ai.response.model":"gpt-5.4-mini","gen_ai.conversation.id":"conv-zero","gen_ai.usage.input_tokens":100,"gen_ai.usage.output_tokens":10}}"#,
            "\n",
            r#"{"type":"span","traceId":"00000000000000000000000000000000","spanId":"0000000000000000","name":"chat claude-sonnet-4.5","startTime":[1775934300,0],"endTime":[1775934301,0],"attributes":{"gen_ai.operation.name":"chat","gen_ai.response.model":"claude-sonnet-4.5","gen_ai.conversation.id":"conv-zero","gen_ai.usage.input_tokens":200,"gen_ai.usage.output_tokens":20}}"#,
        );
        let file = create_test_file(content);

        let messages = parse_copilot_file(file.path());

        let total_input: i64 = messages.iter().map(|m| m.tokens.input).sum();
        let total_output: i64 = messages.iter().map(|m| m.tokens.output).sum();
        assert_eq!(
            (messages.len(), total_input, total_output),
            (2, 300, 30),
            "unrelated zero-id spans were collapsed: {:?}",
            messages
                .iter()
                .map(|m| (m.model_id.clone(), m.tokens.input))
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn zero_top_level_ids_fall_through_to_valid_span_context_ids() {
        // A zero top-level sentinel must not mask a valid nested spanContext
        // identity: duplicate snapshots of the SAME span, identified only via
        // spanContext, must still merge instead of falling back to the
        // line-index key and double counting.
        let content = concat!(
            r#"{"type":"span","traceId":"00000000000000000000000000000000","spanId":"0000000000000000","spanContext":{"traceId":"aaaabbbbccccddddaaaabbbbccccdddd","spanId":"1122334455667788"},"name":"chat gpt-5.4-mini","startTime":[1775934260,0],"endTime":[1775934261,0],"attributes":{"gen_ai.operation.name":"chat","gen_ai.response.model":"gpt-5.4-mini","gen_ai.conversation.id":"conv-ctx","gen_ai.usage.input_tokens":100,"gen_ai.usage.output_tokens":10}}"#,
            "\n",
            r#"{"type":"span","traceId":"00000000000000000000000000000000","spanId":"0000000000000000","spanContext":{"traceId":"aaaabbbbccccddddaaaabbbbccccdddd","spanId":"1122334455667788"},"name":"chat gpt-5.4-mini","startTime":[1775934260,0],"endTime":[1775934262,0],"attributes":{"gen_ai.operation.name":"chat","gen_ai.response.model":"gpt-5.4-mini","gen_ai.conversation.id":"conv-ctx","gen_ai.usage.input_tokens":150,"gen_ai.usage.output_tokens":12}}"#,
        );
        let file = create_test_file(content);

        let messages = parse_copilot_file(file.path());

        assert_eq!(
            messages.len(),
            1,
            "duplicate snapshots with valid spanContext ids behind zero top-level ids must merge: keys {:?}",
            messages
                .iter()
                .map(|m| m.dedup_key.clone())
                .collect::<Vec<_>>()
        );
        assert_eq!(messages[0].tokens.input, 150);
    }

    #[test]
    fn adversarial_spanid_only_duplicates_do_merge() {
        // Duplicate exporter snapshots of the SAME span (same spanId) that lack
        // a traceId. Per the #939 intent these should merge into one message,
        // but the fallback dedup key previously ignored span_id and appended
        // the line index, so they stayed distinct -> double count.
        let content = concat!(
            r#"{"type":"span","spanId":"span-dup","name":"chat gpt-5.4-mini","startTime":[1775934260,0],"endTime":[1775934261,0],"attributes":{"gen_ai.operation.name":"chat","gen_ai.response.model":"gpt-5.4-mini","gen_ai.conversation.id":"conv-dup","gen_ai.usage.input_tokens":100,"gen_ai.usage.output_tokens":10}}"#,
            "\n",
            r#"{"type":"span","spanId":"span-dup","name":"chat gpt-5.4-mini","startTime":[1775934260,0],"endTime":[1775934262,0],"attributes":{"gen_ai.operation.name":"chat","gen_ai.response.model":"gpt-5.4-mini","gen_ai.conversation.id":"conv-dup","gen_ai.usage.input_tokens":150,"gen_ai.usage.output_tokens":12}}"#,
        );
        let file = create_test_file(content);

        let messages = parse_copilot_file(file.path());

        assert_eq!(
            messages.len(),
            1,
            "spanId-only duplicate snapshots were not merged: keys {:?}",
            messages
                .iter()
                .map(|m| m.dedup_key.clone())
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn forward_reference_resolves_trace_context() {
        // The trace map must cover the whole file before any usage resolves:
        // the usage record below carries no model, session, or agent
        // attribute of its own, so all three resolve from the invoke_agent
        // span exported after it. Resolving while streaming would emit it as
        // unknown/unknown-session (or with the trace id as the session
        // fallback).
        let content = r#"{"type":"span","traceId":"trace-fwd","spanId":"chat-fwd","name":"chat gpt-5.4-mini","endTime":[1775934264,0],"attributes":{"gen_ai.operation.name":"chat","gen_ai.usage.input_tokens":40,"gen_ai.usage.output_tokens":7}}
{"type":"span","traceId":"trace-fwd","spanId":"invoke-fwd","name":"invoke_agent","endTime":[1775934260,0],"attributes":{"gen_ai.operation.name":"invoke_agent","gen_ai.request.model":"claude-sonnet-4.6","gen_ai.conversation.id":"conv-fwd","gen_ai.agent.id":"github.copilot.default"}}"#;
        let file = create_test_file(content);

        let messages = parse_copilot_file(file.path());

        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].model_id, "claude-sonnet-4.6");
        assert_eq!(messages[0].session_id, "conv-fwd");
        assert_eq!(messages[0].agent.as_deref(), Some("github.copilot.default"));
        assert_eq!(messages[0].tokens.input, 40);
        assert_eq!(messages[0].tokens.output, 7);
    }

    #[test]
    fn malformed_lines_do_not_shift_line_index_dedup_keys() {
        // The line-index dedup-key fallback counts successfully parsed
        // records, not physical lines: the old shape dropped unparsable lines
        // before enumerating, so a blank or malformed line must not shift the
        // keys of the records after it.
        let content = concat!(
            r#"{"hrTime":[1775934260,0],"spanContext":{"traceId":"trace-noidx","spanId":"turn-a","traceFlags":1},"attributes":{"event.name":"copilot_chat.agent.turn","gen_ai.request.model":"gpt-5.4-mini","gen_ai.usage.input_tokens":10,"gen_ai.usage.output_tokens":2},"_body":"copilot_chat.agent.turn"}"#,
            "\n",
            "\n",
            r#"{"not json"#,
            "\n",
            r#"{"hrTime":[1775934261,0],"spanContext":{"traceId":"trace-noidx","spanId":"turn-b","traceFlags":1},"attributes":{"event.name":"copilot_chat.agent.turn","gen_ai.request.model":"gpt-5.4-mini","gen_ai.usage.input_tokens":11,"gen_ai.usage.output_tokens":3},"_body":"copilot_chat.agent.turn"}"#,
        );
        let file = create_test_file(content);

        let messages = parse_copilot_file(file.path());

        assert_eq!(messages.len(), 2);
        let mut keys: Vec<String> = messages
            .iter()
            .filter_map(|m| m.dedup_key.clone())
            .collect();
        keys.sort();
        assert_eq!(
            keys,
            vec![
                format!(
                    "file:{}:agent-turn:trace-noidx:idx-0",
                    file_scope(file.path())
                ),
                format!(
                    "file:{}:agent-turn:trace-noidx:idx-1",
                    file_scope(file.path())
                ),
            ],
            "unparsable lines must not shift fallback keys: {keys:?}",
        );
    }

    /// The trace map and the usage it attributes must come from the same
    /// bytes. Copilot CLI appends to the live export while a scan runs, so a
    /// parser that reopened the file to emit usage against a map built by an
    /// earlier walk emitted a usage record whose context landed after that
    /// walk hit EOF. The export path here starts as a symlink to a FIFO, so
    /// the test knows when the parser has opened it; while that first open
    /// is being served, the link is swapped to a regular file holding the
    /// export grown by one usage/context pair, which any later open then
    /// sees. That is an append between two reads, made deterministic.
    /// Whatever view the parser reads, every usage row it emits must resolve
    /// against the context in that same view. Both sides of the rendezvous
    /// are bounded: the parse runs under a deadline, and its result is
    /// asserted before the writer is joined, so a parser that stopped
    /// opening the export fails this test instead of hanging it.
    #[cfg(unix)]
    #[test]
    fn usage_and_trace_context_come_from_one_read() {
        use std::ffi::CString;
        use std::fs::OpenOptions;

        const FIRST: &str = concat!(
            r#"{"type":"span","traceId":"trace-1","spanId":"chat-1","name":"chat gpt-5.4-mini","endTime":[1775934264,0],"attributes":{"gen_ai.operation.name":"chat","gen_ai.usage.input_tokens":40,"gen_ai.usage.output_tokens":7}}"#,
            "\n",
            r#"{"type":"span","traceId":"trace-1","spanId":"invoke-1","name":"invoke_agent","endTime":[1775934260,0],"attributes":{"gen_ai.operation.name":"invoke_agent","gen_ai.request.model":"claude-sonnet-4.6","gen_ai.conversation.id":"conv-1","gen_ai.agent.id":"github.copilot.default"}}"#,
            "\n",
        );
        const APPENDED: &str = concat!(
            r#"{"type":"span","traceId":"trace-2","spanId":"chat-2","name":"chat gpt-5.4-mini","endTime":[1775934274,0],"attributes":{"gen_ai.operation.name":"chat","gen_ai.usage.input_tokens":41,"gen_ai.usage.output_tokens":8}}"#,
            "\n",
            r#"{"type":"span","traceId":"trace-2","spanId":"invoke-2","name":"invoke_agent","endTime":[1775934270,0],"attributes":{"gen_ai.operation.name":"invoke_agent","gen_ai.request.model":"claude-sonnet-4.6","gen_ai.conversation.id":"conv-2","gen_ai.agent.id":"github.copilot.default"}}"#,
            "\n",
        );

        let dir = tempfile::tempdir().unwrap();
        let fifo = dir.path().join("first-open.fifo");
        let grown = dir.path().join("grown.jsonl");
        let export = dir.path().join("otel.jsonl");
        let c_path = CString::new(fifo.to_string_lossy().as_bytes()).unwrap();
        // SAFETY: `c_path` is a NUL-terminated path inside a fresh temp directory.
        assert_eq!(unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) }, 0);
        std::fs::write(&grown, format!("{FIRST}{APPENDED}")).unwrap();
        std::os::unix::fs::symlink(&fifo, &export).unwrap();

        // Blocking on purpose: the write-only open waits for the parser to
        // open the export for reading, and that wait *is* the rendezvous —
        // it is what orders the swap below after the parser's open. Do not
        // add O_NONBLOCK to make this fail fast instead. This thread often
        // reaches the open first, and a nonblocking write-only open of a
        // FIFO with no reader yet fails with ENXIO, which kills the writer
        // and leaves the parser blocked in its own open forever.
        let writer = {
            let swap = dir.path().join("swap");
            let (fifo, grown, export) = (fifo.clone(), grown.clone(), export.clone());
            std::thread::spawn(move || {
                let mut first = OpenOptions::new()
                    .write(true)
                    .open(&fifo)
                    .expect("writer could not open the FIFO for writing");
                first
                    .write_all(FIRST.as_bytes())
                    .expect("writer could not write the first export to the FIFO");
                // Re-point the export before ending the first read with EOF,
                // so the swap is ordered before anything the parser does next.
                std::os::unix::fs::symlink(&grown, &swap)
                    .expect("writer could not link the grown export");
                std::fs::rename(&swap, &export).expect("writer could not swap the export");
                drop(first);
            })
        };

        // Parse on its own thread under a deadline. Neither side of a FIFO
        // rendezvous can unblock the other once that other side is gone: if
        // the writer ever fails its open, the parser waits in its own open
        // for a writer that is never coming. Bounding the wait reports that
        // as a failed test instead of a CI job that runs to the runner
        // timeout.
        let messages = {
            let (tx, rx) = std::sync::mpsc::channel();
            let export = export.clone();
            std::thread::spawn(move || {
                let _ = tx.send(parse_copilot_file(&export));
            });
            match rx.recv_timeout(std::time::Duration::from_secs(30)) {
                Ok(messages) => messages,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                    panic!("parse_copilot_file did not return in 30s: it is blocked opening the FIFO export, so the writer never opened the write end")
                }
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    panic!("parse_copilot_file panicked; its own panic is printed above")
                }
            }
        };

        // Assert before joining the writer: a parser that read nothing never
        // opened the FIFO, so the writer is still blocked in its own open and
        // joining it here would hang the test instead of failing it.
        assert!(!messages.is_empty());
        writer.join().unwrap();
        for message in &messages {
            assert_eq!(
                message.model_id, "claude-sonnet-4.6",
                "usage in session {} resolved its model from a different read than its context",
                message.session_id
            );
            assert!(
                message.session_id.starts_with("conv-"),
                "usage fell back to the trace id as its session: {}",
                message.session_id
            );
            assert_eq!(
                message.agent.as_deref(),
                Some("github.copilot.default"),
                "usage in session {} lost its trace-level agent",
                message.session_id
            );
        }
    }
}

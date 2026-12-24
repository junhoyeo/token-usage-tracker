//! OpenClaw session parser
//!
//! OpenClaw keeps its transcripts in two stores, and both carry the same event
//! shape (`{"type":"message","id":…,"message":{"role":…,"usage":…}}`), so one
//! ingest path reads them:
//!
//! - Current OpenClaw (2026.x) writes every live transcript into a per-agent
//!   SQLite database, `~/.openclaw/agents/<agentId>/agent/openclaw-agent.sqlite`,
//!   table `transcript_events`. Payloads are either `event_json` text or zstd
//!   `event_zstd` blobs with their decoded length in `event_utf8_bytes`.
//!   Deleted and reset sessions remain in `session_transcript_archives` as
//!   identity or zstd JSONL blobs, including before their file is published.
//! - Legacy installs wrote one JSONL file per session under
//!   `~/.openclaw/agents/<agentId>/sessions/`, indexed by `sessions.json`.
//!   Current OpenClaw still publishes `<id>.jsonl.deleted.<ts>` /
//!   `<id>.jsonl.reset.<ts>` archives into that directory, and `openclaw
//!   doctor --fix` imports legacy JSONL history into SQLite while leaving the
//!   original files in place.
//!
//! Because a migrated transcript can therefore exist in both stores at once,
//! every assistant message that carries an event id gets a stable dedup key
//! built from the event itself (`openclaw:<event id>:<timestamp>:<input>:
//! <output>`), so the SQLite row and the JSONL line for one event agree on it
//! and so do the copies a `/fork` writes under a new session id; the caller
//! keeps the first copy it sees (SQLite first) and drops the rest. An event
//! without its own timestamp is keyed by its id and usage alone
//! (`openclaw:<event id>:<input>:<output>`), never by the timestamp a store
//! fills in for it, since the two stores fill it in differently.
//!
//! Turns OpenClaw runs through the Codex app-server harness are a special
//! case: the transcript only mirrors the final assistant message of each turn,
//! carrying the usage of the *last* model response, while Codex's own rollout
//! (under the agent's `codex-home`, or a shared user Codex home) records every
//! response. Those mirror rows are keyed `openclaw:codex-mirror:<thread
//! id>:<turn id>:…` so the caller can replace each one with the rollout's
//! record of that turn when it has one.

use super::utils::{
    file_modified_timestamp_ms, for_each_archive_line, for_each_json_line, open_readonly_sqlite,
    parse_json_line, read_file_or_none, sqlite_for_each_row_on, timestamp_secs_to_ms, CamelUsage,
    MAX_ARCHIVE_BYTES,
};
use super::{SharedStr, UnifiedMessage};
use rusqlite::OptionalExtension;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tracing::{debug, warn};

/// Basename of the per-agent SQLite database that holds live transcripts.
pub const OPENCLAW_AGENT_DB_FILENAME: &str = "openclaw-agent.sqlite";

/// Basename OpenClaw reserves for its process-held incognito database. It is a
/// lexical sentinel rather than a file worth parsing, so discovery skips it.
pub const OPENCLAW_INCOGNITO_AGENT_DB_FILENAME: &str = "incognito-openclaw-agent.sqlite";

/// Directory OpenClaw hands Codex app-server as `CODEX_HOME` inside each agent
/// directory (`appServer.homeScope: "agent"`, the default), so the rollouts of
/// the turns it drives through Codex live at
/// `<agents root>/<agentId>/agent/codex-home/sessions/**/rollout-*.jsonl`.
pub const OPENCLAW_CODEX_HOME_DIRNAME: &str = "codex-home";

/// Legacy OpenClaw CLI authentication homes live under an agent as
/// `agent/cli-auth/codex/<profile>/`. Their Codex session trees are owned by
/// that agent even though old rollouts identify their originator as `codex_exec`.
const OPENCLAW_CLI_AUTH_DIRNAME: &str = "cli-auth";

/// Directory `openclaw doctor` moves legacy JSONL into once the SQLite store
/// exists, beside the agent's `sessions/`: `<agentId>/session-sqlite-import-
/// archive/<archive key>.<original basename>.imported-<ts>`. A transcript it
/// imported gets its session key as the archive key and its events are in
/// SQLite; history it found unreferenced is not imported at all and gets
/// `OPENCLAW_UNREFERENCED_ARCHIVE_PREFIX` instead, so those files are the
/// only record of their sessions.
pub const OPENCLAW_IMPORT_ARCHIVE_DIRNAME: &str = "session-sqlite-import-archive";

/// Archive key, with its separator, of the unreferenced history above.
const OPENCLAW_UNREFERENCED_ARCHIVE_PREFIX: &str = "archive-tier.";

/// Scope prefix OpenClaw's Codex extension puts on the `idempotencyKey` of
/// every message it mirrors from an app-server thread:
/// `codex-app-server:<thread id>:<turn id>:assistant`.
const CODEX_MIRROR_IDEMPOTENCY_PREFIX: &str = "codex-app-server:";

/// Dedup-key namespace of an assistant row that mirrors a Codex app-server
/// turn: `openclaw:codex-mirror:<thread id>:<turn id>:` followed by the same
/// event identity as any other row. The thread and turn up front let the lane
/// match the row against the rollout's record of that turn without a second
/// field on the message. The turn segment is empty when the mirror named none.
pub(crate) const CODEX_MIRROR_DEDUP_PREFIX: &str = "openclaw:codex-mirror:";

/// The Codex app-server turn a transcript row mirrors: thread id, and the
/// turn id when the row names one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CodexMirrorTurn<'a> {
    pub thread: &'a str,
    pub turn: Option<&'a str>,
}

/// Dedup key of one assistant event.
///
/// Keyed by the event's own identity and content rather than by session so
/// that every copy of it collapses: the SQLite row and the retained JSONL
/// line of a migrated transcript, and the copies OpenClaw writes under a new
/// session id when a session is forked (`/fork` copies the visible path with
/// its ids, timestamps and usage intact). An 8-character event id alone could
/// collide across sessions; the millisecond timestamp and token counts make
/// that vanishingly unlikely. An event without a timestamp of its own is
/// keyed by its id and usage alone: the timestamp a store fills in for it
/// differs between the stores and between a session and its fork copy, so it
/// cannot take part, and scoping the key to the session instead would count
/// each fork copy again.
fn openclaw_dedup_key(
    event_id: &str,
    mirror: Option<CodexMirrorTurn<'_>>,
    timestamp: Option<i64>,
    tokens: &crate::TokenBreakdown,
) -> String {
    let identity = match timestamp {
        Some(timestamp) => format!("{event_id}:{timestamp}:{}:{}", tokens.input, tokens.output),
        None => format!("{event_id}:{}:{}", tokens.input, tokens.output),
    };
    match mirror {
        Some(CodexMirrorTurn { thread, turn }) => {
            let turn = turn.unwrap_or_default();
            format!("{CODEX_MIRROR_DEDUP_PREFIX}{thread}:{turn}:{identity}")
        }
        None => format!("openclaw:{identity}"),
    }
}

/// The Codex app-server turn a dedup key mirrors, if any.
pub(crate) fn codex_mirror_turn_from_dedup_key(dedup_key: &str) -> Option<CodexMirrorTurn<'_>> {
    let mut segments = dedup_key
        .strip_prefix(CODEX_MIRROR_DEDUP_PREFIX)?
        .split(':');
    let thread = segments.next().filter(|thread| !thread.is_empty())?;
    let turn = segments.next().filter(|turn| !turn.is_empty());
    Some(CodexMirrorTurn { thread, turn })
}

/// What one JSONL file found under an OpenClaw agents root is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OpenClawJsonlKind {
    /// A session transcript or published archive: the OpenClaw event format.
    Transcript,
    /// A Codex rollout inside an agent-owned Codex home: Codex's own format,
    /// recording the turns OpenClaw drove through Codex app-server.
    CodexRollout,
    /// Anything else Codex keeps in that home (`history.jsonl`, logs). Not
    /// usage in either format.
    CodexHomeOther,
}

/// Classify a JSONL path the OpenClaw scan produced. The agents root is walked
/// whole, so agent-owned Codex homes come along with the transcripts.
pub(crate) fn classify_openclaw_jsonl(path: &Path) -> OpenClawJsonlKind {
    let components: Vec<&std::ffi::OsStr> = path.components().map(|c| c.as_os_str()).collect();
    for index in 1..components.len() {
        if components[index] == OPENCLAW_CODEX_HOME_DIRNAME && components[index - 1] == "agent" {
            return match components.get(index + 1).and_then(|c| c.to_str()) {
                Some("sessions") | Some("archived_sessions") => OpenClawJsonlKind::CodexRollout,
                _ => OpenClawJsonlKind::CodexHomeOther,
            };
        }
        // Do not match a generic `cli-auth` session: the `codex/<profile>`
        // components make this a Codex home OpenClaw owns, rather than an
        // OpenClaw transcript whose session happened to use those names.
        if components[index] == OPENCLAW_CLI_AUTH_DIRNAME
            && components[index - 1] == "agent"
            && components
                .get(index + 1)
                .is_some_and(|component| *component == "codex")
        {
            return match components.get(index + 3).and_then(|c| c.to_str()) {
                Some("sessions") | Some("archived_sessions") => OpenClawJsonlKind::CodexRollout,
                _ => OpenClawJsonlKind::CodexHomeOther,
            };
        }
    }
    OpenClawJsonlKind::Transcript
}

/// How long a read waits on a transient lock. OpenClaw holds the database open
/// in WAL mode while the gateway runs, so readers normally never block, but a
/// checkpoint or recovery can hold an exclusive lock for a moment.
const OPENCLAW_SQLITE_BUSY_TIMEOUT: Duration = Duration::from_millis(1500);

fn for_each_transcript_line(path: &Path, sink: &mut dyn FnMut(usize, &str)) -> bool {
    if path.extension().is_none_or(|extension| extension != "zst") {
        for_each_json_line(path, sink);
        return true;
    }

    match for_each_archive_line(path, MAX_ARCHIVE_BYTES, sink) {
        Ok(()) => true,
        Err(error) => {
            tracing::warn!(path = %path.display(), %error, "Skipping OpenClaw archive");
            false
        }
    }
}

#[derive(Debug, Deserialize)]
struct SessionIndex {
    #[serde(flatten)]
    sessions: HashMap<String, SessionEntry>,
}

#[derive(Debug, Deserialize)]
struct SessionEntry {
    #[serde(rename = "sessionId")]
    session_id: String,
    #[serde(rename = "sessionFile")]
    session_file: Option<String>,
    #[serde(flatten)]
    names: SessionNames,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct SessionNames {
    title: serde_json::Value,
    label: serde_json::Value,
    display_name: serde_json::Value,
}

impl SessionNames {
    fn title(&self) -> Option<SharedStr> {
        [&self.title, &self.label, &self.display_name]
            .into_iter()
            .filter_map(serde_json::Value::as_str)
            .map(str::trim)
            .find(|name| !name.is_empty())
            .map(SharedStr::from)
    }
}

#[derive(Debug, Deserialize)]
struct OpenClawEntry {
    #[serde(rename = "type")]
    entry_type: String,
    /// Stable per-session event id. OpenClaw assigns one to every transcript
    /// entry and preserves it when it migrates a JSONL transcript into SQLite,
    /// which is what makes cross-store deduplication possible.
    id: Option<String>,
    message: Option<OpenClawMessage>,
    #[serde(rename = "customType")]
    custom_type: Option<String>,
    data: Option<OpenClawModelData>,
    #[serde(rename = "modelId")]
    model_id: Option<String>,
    provider: Option<String>,
}

/// `api` OpenClaw stamps on assistant rows it writes itself for transcript
/// bookkeeping (channel delivery mirrors, gateway-injected notices). They
/// carry `provider: "openclaw"`, a model of [`OPENCLAW_TRANSCRIPT_ONLY_MODELS`]
/// and an all-zero usage block; they are not model output and count nothing.
/// See `src/shared/transcript-only-openclaw-assistant.ts` upstream.
const OPENCLAW_TRANSCRIPT_ARTIFACT_API: &str = "openclaw-transcript";
const OPENCLAW_TRANSCRIPT_ARTIFACT_PROVIDER: &str = "openclaw";
const OPENCLAW_TRANSCRIPT_ONLY_MODELS: [&str; 2] = ["delivery-mirror", "gateway-injected"];

#[derive(Debug, Deserialize)]
struct OpenClawMessage {
    role: Option<String>,
    usage: Option<CamelUsage>,
    timestamp: Option<i64>,
    provider: Option<String>,
    model: Option<String>,
    api: Option<String>,
    /// Set by OpenClaw's Codex extension on the assistant message it mirrors
    /// from an app-server turn (see [`CODEX_MIRROR_IDEMPOTENCY_PREFIX`]).
    #[serde(rename = "idempotencyKey")]
    idempotency_key: Option<String>,
}

impl OpenClawMessage {
    /// True for an assistant row OpenClaw authored as transcript bookkeeping
    /// rather than as a model response.
    fn is_transcript_artifact(&self) -> bool {
        if self.api.as_deref() == Some(OPENCLAW_TRANSCRIPT_ARTIFACT_API) {
            return true;
        }
        self.provider.as_deref() == Some(OPENCLAW_TRANSCRIPT_ARTIFACT_PROVIDER)
            && self
                .model
                .as_deref()
                .is_some_and(|model| OPENCLAW_TRANSCRIPT_ONLY_MODELS.contains(&model))
    }

    /// The Codex app-server turn this message mirrors, if any. The key is
    /// `codex-app-server:<thread id>:<turn id>:assistant`; a key that stops
    /// after the thread still identifies the thread.
    fn codex_mirror_turn(&self) -> Option<CodexMirrorTurn<'_>> {
        let mut segments = self
            .idempotency_key
            .as_deref()?
            .strip_prefix(CODEX_MIRROR_IDEMPOTENCY_PREFIX)?
            .split(':');
        let thread = segments.next().filter(|thread| !thread.is_empty())?;
        let turn = segments
            .next()
            .filter(|turn| !turn.is_empty() && *turn != "assistant");
        Some(CodexMirrorTurn { thread, turn })
    }
}

#[derive(Debug, Deserialize)]
struct OpenClawModelData {
    provider: Option<String>,
    #[serde(rename = "modelId")]
    model_id: Option<String>,
}

/// Model and provider carried forward between the events of one session, fed
/// by `model_change` / `model-snapshot` events and by each emitted message.
#[derive(Debug, Default)]
struct OpenClawSessionState {
    current_model: Option<String>,
    current_provider: Option<String>,
}

/// The inputs the two stores resolve differently for one event.
struct OpenClawEventContext<'a> {
    session_id: &'a str,
    /// Used when the assistant message carries no `timestamp` of its own: the
    /// file mtime for JSONL, the row's `created_at` for SQLite.
    fallback_timestamp: i64,
    /// Session-level provider/model recorded by the store itself (SQLite
    /// `session_windows`). Consulted only after the message and the
    /// in-transcript model events, because they describe the session's
    /// *current* model while earlier messages may have used another one.
    session_provider: Option<&'a str>,
    session_model: Option<&'a str>,
}

fn non_empty(value: String) -> Option<String> {
    if value.is_empty() {
        None
    } else {
        Some(value)
    }
}

/// Feed one transcript event through the shared interpretation. Returns the
/// usage message for an assistant event with usage, and `None` for everything
/// else (user/tool events, model bookkeeping, unknown types).
fn ingest_openclaw_entry(
    entry: OpenClawEntry,
    state: &mut OpenClawSessionState,
    ctx: &OpenClawEventContext<'_>,
) -> Option<UnifiedMessage> {
    match entry.entry_type.as_str() {
        "model_change" => {
            if let Some(model) = entry.model_id {
                state.current_model = Some(model);
            }
            if let Some(provider) = entry.provider {
                state.current_provider = Some(provider);
            }
            None
        }
        "custom" => {
            if entry.custom_type.as_deref() != Some("model-snapshot") {
                return None;
            }

            if let Some(data) = entry.data {
                if let Some(model) = data.model_id {
                    state.current_model = Some(model);
                }
                if let Some(provider) = data.provider {
                    state.current_provider = Some(provider);
                }
            }
            None
        }
        "message" => {
            let msg = entry.message?;
            if msg.role.as_deref() != Some("assistant") || msg.is_transcript_artifact() {
                return None;
            }

            let mirror: Option<(String, Option<String>)> = msg
                .codex_mirror_turn()
                .map(|turn| (turn.thread.to_string(), turn.turn.map(str::to_string)));
            let usage = msg.usage?;

            let message_model = msg.model.and_then(non_empty);
            let model = message_model
                .clone()
                .or_else(|| state.current_model.clone().and_then(non_empty))
                .or_else(|| ctx.session_model.map(str::to_string).and_then(non_empty))?;
            let message_provider = msg.provider.and_then(non_empty);
            let observed_provider = message_provider
                .clone()
                .or_else(|| state.current_provider.clone().and_then(non_empty));
            let provider = observed_provider
                .clone()
                .or_else(|| ctx.session_provider.map(str::to_string).and_then(non_empty))
                .unwrap_or_else(|| "unknown".to_string());
            let billing_identity = if let Some(provider) = message_provider.as_deref() {
                super::BillingIdentity::from_explicit(
                    Some(provider),
                    super::BillingIdentityOrigin::ExplicitRecord,
                )
            } else if let Some(provider) = observed_provider.as_deref() {
                super::BillingIdentity::from_explicit(
                    Some(provider),
                    super::BillingIdentityOrigin::ExplicitSession,
                )
            } else {
                // `session_windows` stores only the session's current route. It
                // is useful attribution fallback, but cannot establish which
                // route an older transcript event was billed through.
                super::BillingIdentity::Unknown
            };

            if let Some(model) = message_model {
                state.current_model = Some(model);
            }
            if let Some(provider) = message_provider {
                state.current_provider = Some(provider);
            }
            let timestamp = msg.timestamp.unwrap_or(ctx.fallback_timestamp);
            let cost = usage.cost.as_ref().and_then(|c| c.total).unwrap_or(0.0);
            let tokens = usage.to_breakdown_with_reasoning();
            let dedup_key = entry.id.and_then(non_empty).map(|id| {
                openclaw_dedup_key(
                    &id,
                    mirror.as_ref().map(|(thread, turn)| CodexMirrorTurn {
                        thread,
                        turn: turn.as_deref(),
                    }),
                    msg.timestamp,
                    &tokens,
                )
            });

            let mut message = UnifiedMessage::new_with_dedup(
                "openclaw",
                model,
                provider,
                ctx.session_id,
                timestamp,
                tokens,
                cost.max(0.0),
                dedup_key,
            );
            message.billing_identity = billing_identity;
            Some(message)
        }
        _ => None,
    }
}

fn read_session_index(index_path: &Path) -> Option<SessionIndex> {
    let mut bytes = read_file_or_none(index_path)?;
    simd_json::from_slice(&mut bytes).ok()
}

pub fn parse_openclaw_index(index_path: &Path) -> Vec<UnifiedMessage> {
    let Some(index) = read_session_index(index_path) else {
        return Vec::new();
    };

    let mut all_messages = Vec::new();
    let index_dir = index_path.parent().unwrap_or_else(|| Path::new("."));

    for (_key, entry) in index.sessions {
        let session_path = resolve_session_path(index_dir, &entry);
        if session_path.exists() {
            all_messages.extend(parse_openclaw_session(&session_path, &entry.session_id));
        }
    }

    all_messages
}

type SessionTitles = HashMap<String, Option<SharedStr>>;

#[derive(Clone, PartialEq, Eq, Hash)]
enum SessionTitleScope {
    Agent(PathBuf),
    Legacy(PathBuf),
}

#[derive(Default)]
struct SessionTitleSources<'a> {
    sqlite: Option<(&'a Path, &'a mut [UnifiedMessage])>,
    jsonl: Vec<&'a mut [UnifiedMessage]>,
}

fn canonical_title_dir(dir: &Path) -> PathBuf {
    dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf())
}

/// Read names after loading cached usage, once for each agent's stores. SQLite
/// is authoritative for IDs it knows, even when only a JSONL archive has usage.
pub(crate) fn apply_session_titles<'a>(
    sqlite: impl IntoIterator<Item = (&'a Path, &'a mut [UnifiedMessage])>,
    jsonl: impl IntoIterator<Item = (&'a Path, &'a mut [UnifiedMessage])>,
) {
    let mut groups: HashMap<SessionTitleScope, SessionTitleSources<'_>> = HashMap::new();
    let mut index_owners: HashMap<PathBuf, Option<PathBuf>> = HashMap::new();
    for (path, messages) in sqlite {
        if let Some(agent) = path.parent().and_then(Path::parent) {
            let agent = canonical_title_dir(agent);
            let dir = canonical_title_dir(&agent.join("sessions"));
            // An ordinary transcript can refer to a database only when the
            // physical index directory belongs to a single agent.
            index_owners
                .entry(dir)
                .and_modify(|owner| *owner = None)
                .or_insert_with(|| Some(agent.clone()));
            groups
                .entry(SessionTitleScope::Agent(agent))
                .or_default()
                .sqlite = Some((path, messages));
        }
    }
    let mut scopes = HashMap::new();
    for (path, messages) in jsonl {
        if let Some(dir) = path.parent().filter(|_| !messages.is_empty()) {
            // The scanner deduplicates paths but can retain an extra root's
            // spelling. Resolve it once per directory before matching stores.
            let scope = scopes.entry(dir).or_insert_with(|| {
                // An import archive belongs to its own agent even when that
                // agent shares its ordinary sessions directory.
                if dir.file_name() == Some(OPENCLAW_IMPORT_ARCHIVE_DIRNAME.as_ref()) {
                    return dir
                        .parent()
                        .map(canonical_title_dir)
                        .map(SessionTitleScope::Agent);
                }
                let dir = canonical_title_dir(dir);
                match index_owners.get(&dir) {
                    Some(owner) => owner.clone().map(SessionTitleScope::Agent),
                    None => Some(SessionTitleScope::Legacy(dir)),
                }
            });
            if let Some(scope) = scope {
                groups
                    .entry(scope.clone())
                    .or_default()
                    .jsonl
                    .push(messages);
            }
        }
    }
    for (scope, mut sources) in groups {
        let legacy_dir = match scope {
            SessionTitleScope::Agent(agent) => {
                let dir = canonical_title_dir(&agent.join("sessions"));
                index_owners
                    .get(&dir)
                    .is_none_or(|owner| owner.as_ref() == Some(&agent))
                    .then_some(dir)
            }
            SessionTitleScope::Legacy(dir) => Some(dir),
        };
        let sqlite_titles = sources
            .sqlite
            .as_ref()
            .map(|(path, messages)| {
                let ids = messages
                    .iter()
                    .chain(sources.jsonl.iter().map(|batch| &batch[0]))
                    .map(|message| message.session_id.as_str())
                    .collect();
                read_sqlite_session_titles(path, ids)
            })
            .transpose();
        let mut legacy = None;
        let mut resolve = |id: &str| {
            // A failed SQLite read says nothing about whether the name was
            // cleared, so it must not restore a potentially stale legacy name.
            let sqlite = sqlite_titles.as_ref().ok()?;
            if let Some(title) = sqlite.as_ref().and_then(|titles| titles.get(id)) {
                return title.clone();
            }
            let dir = legacy_dir.as_ref()?;
            legacy
                .get_or_insert_with(|| read_legacy_session_titles(dir))
                .get(id)
                .cloned()
                .flatten()
        };
        if let Some((_, messages)) = sources.sqlite.as_mut() {
            for message in messages.iter_mut() {
                message.session_title = resolve(message.session_id.as_str());
            }
        }
        for messages in sources.jsonl {
            let title = resolve(messages[0].session_id.as_str());
            for message in messages {
                message.session_title.clone_from(&title);
            }
        }
    }
}

fn read_legacy_session_titles(dir: &Path) -> SessionTitles {
    let mut titles = SessionTitles::new();
    if let Some(index) = read_session_index(&dir.join("sessions.json")) {
        for entry in index.sessions.into_values() {
            let Some(title) = entry.names.title() else {
                continue;
            };
            // Aliases that disagree do not name this session reliably.
            titles
                .entry(entry.session_id)
                .and_modify(|previous| {
                    if previous.as_ref() != Some(&title) {
                        *previous = None;
                    }
                })
                .or_insert(Some(title));
        }
    }
    titles
}

pub fn parse_openclaw_transcript(transcript_path: &Path) -> Vec<UnifiedMessage> {
    let session_id = match transcript_path
        .file_name()
        .and_then(|n| {
            n.to_string_lossy()
                .split_once(".jsonl")
                .map(|(id, _)| id.to_string())
        })
        .filter(|id| !id.is_empty())
    {
        Some(id) => id,
        None => return Vec::new(),
    };
    let session_id = import_archive_session_id(transcript_path, &session_id);

    parse_openclaw_session(transcript_path, session_id)
}

/// The session id behind a filename in the doctor's import archive.
///
/// Unreferenced history is archived as `archive-tier.<original basename>`,
/// so its session id is what follows the archive key; anywhere else, and for
/// any other archive key, the stem is the session id. Imported transcripts
/// keep their session-key prefix on purpose: their events are in SQLite and
/// the copy collapses on the event dedup key, so its spelling never shows.
fn import_archive_session_id<'a>(transcript_path: &Path, stem: &'a str) -> &'a str {
    let in_import_archive = transcript_path
        .parent()
        .and_then(Path::file_name)
        .is_some_and(|dir| dir == OPENCLAW_IMPORT_ARCHIVE_DIRNAME);
    if !in_import_archive {
        return stem;
    }
    stem.strip_prefix(OPENCLAW_UNREFERENCED_ARCHIVE_PREFIX)
        .filter(|id| !id.is_empty())
        .unwrap_or(stem)
}

fn resolve_session_path(index_dir: &Path, entry: &SessionEntry) -> PathBuf {
    match entry
        .session_file
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(session_file) => {
            let path = Path::new(session_file);
            if path.is_absolute() {
                path.to_path_buf()
            } else {
                index_dir.join(path)
            }
        }
        None => index_dir.join(format!("{}.jsonl", entry.session_id)),
    }
}

fn parse_openclaw_session(session_path: &Path, session_id: &str) -> Vec<UnifiedMessage> {
    // Get file modification time as fallback for missing timestamps
    let file_mtime_ms = std::fs::metadata(session_path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);

    let ctx = OpenClawEventContext {
        session_id,
        fallback_timestamp: file_mtime_ms,
        session_provider: None,
        session_model: None,
    };
    let mut messages = Vec::with_capacity(64);
    let mut state = OpenClawSessionState::default();
    let mut buffer = Vec::with_capacity(4096);

    let ok = for_each_transcript_line(session_path, &mut |_index, trimmed| {
        let Some(entry) = parse_json_line::<OpenClawEntry>(trimmed, &mut buffer) else {
            return;
        };
        if let Some(message) = ingest_openclaw_entry(entry, &mut state, &ctx) {
            messages.push(message);
        }
    });

    if !ok {
        return Vec::new();
    }

    messages
}

// OpenClaw's transcript-payload.ts bounds both the zstd frame and its decoded
// UTF-8 bytes at 4 MiB. Check before allocating, including on damaged stores.
const MAX_COMPRESSED_EVENT_BYTES: i64 = 4 * 1024 * 1024;

fn decode_compressed_event(payload: &[u8], raw_bytes: i64) -> std::io::Result<String> {
    if !(1..=MAX_COMPRESSED_EVENT_BYTES).contains(&raw_bytes)
        || payload.is_empty()
        || payload.len() > MAX_COMPRESSED_EVENT_BYTES as usize
    {
        return Err(std::io::Error::other(
            "invalid compressed transcript payload bounds",
        ));
    }
    let decoded = zstd::bulk::decompress(payload, raw_bytes as usize)?;
    if decoded.len() != raw_bytes as usize {
        return Err(std::io::Error::other(
            "compressed transcript payload length mismatch",
        ));
    }
    String::from_utf8(decoded).map_err(std::io::Error::other)
}

fn transcript_event_json(row: &rusqlite::Row<'_>) -> rusqlite::Result<String> {
    if let Some(json) = row.get::<_, Option<String>>(1)? {
        return Ok(json);
    }
    // Borrow the blob so even an oversized corrupt row is checked before copying.
    let value = row.get_ref(5)?;
    let payload = value.as_blob().map_err(|err| {
        rusqlite::Error::FromSqlConversionFailure(5, value.data_type(), Box::new(err))
    })?;
    decode_compressed_event(payload, row.get(6)?).map_err(|err| {
        rusqlite::Error::FromSqlConversionFailure(5, value.data_type(), Box::new(err))
    })
}

/// Whether the store has the requested transcript table. `Err` when the probe
/// itself failed — a store another process holds exclusively, an unreadable
/// file — which says nothing about the schema.
fn has_table(conn: &rusqlite::Connection, table: &str) -> rusqlite::Result<bool> {
    match conn.query_row(
        "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1",
        [table],
        |row| row.get::<_, i64>(0),
    ) {
        Ok(_) => Ok(true),
        Err(rusqlite::Error::QueryReturnedNoRows) => Ok(false),
        Err(err) => Err(err),
    }
}

/// What one read of a per-agent store produced.
#[derive(Debug, Default)]
pub(crate) struct OpenClawSqliteScan {
    pub messages: Vec<UnifiedMessage>,
    /// False when the store was not read to the end: it could not be opened,
    /// iteration stopped partway, or a payload could not be decoded. `messages`
    /// is then a subset of the store, worth reporting (a lower bound beats nothing)
    /// but not worth caching, or every later scan would replay the shortfall
    /// until the file happens to change. A store with no transcript table is
    /// complete when neither transcript table exists: there was nothing to read.
    pub complete: bool,
}

/// Parse every assistant usage event in one per-agent OpenClaw database.
///
/// Sessions whose `agent_harness_id` is `codex` (OpenClaw running Codex
/// app-server as its agent runtime) are read like any other: OpenClaw mirrors
/// the final assistant message of each Codex turn into its own transcript with
/// the usage of that turn's last model response. Those rows come out keyed by
/// the Codex thread and turn (see `CODEX_MIRROR_DEDUP_PREFIX`); the caller
/// swaps each for the rollout's record of that turn when it has read one, and
/// keeps it otherwise, so the usage is never silently dropped. The legacy JSONL
/// parser never filtered on the harness either.
pub fn parse_openclaw_sqlite(db_path: &Path) -> Vec<UnifiedMessage> {
    scan_openclaw_sqlite(db_path).messages
}

/// [`parse_openclaw_sqlite`], also saying whether the store was read to the
/// end. The cached lane needs the distinction; see [`OpenClawSqliteScan`].
pub(crate) fn scan_openclaw_sqlite(db_path: &Path) -> OpenClawSqliteScan {
    let conn = match open_readonly_sqlite(db_path) {
        Ok(conn) => conn,
        Err(err) => {
            warn!(
                db_path = %db_path.display(),
                error = %err,
                "Failed to open OpenClaw agent database"
            );
            return OpenClawSqliteScan {
                messages: Vec::new(),
                complete: false,
            };
        }
    };
    if let Err(err) = conn.busy_timeout(OPENCLAW_SQLITE_BUSY_TIMEOUT) {
        debug!(
            db_path = %db_path.display(),
            error = %err,
            "Failed to set OpenClaw agent database busy timeout"
        );
    }

    // Deletion/reset can move events into an archive while a scan is running.
    // Read both stores from one snapshot so that transition cannot lose usage.
    let conn = match conn.unchecked_transaction() {
        Ok(transaction) => transaction,
        Err(error) => {
            warn!(db_path = %db_path.display(), %error, "Failed to start OpenClaw transcript snapshot");
            return OpenClawSqliteScan {
                messages: Vec::new(),
                complete: false,
            };
        }
    };

    // A partial install or a pre-transcript schema has nothing to read; that
    // is expected, not a fault worth logging on every scan. A probe that
    // could not run at all is a store that was not read.
    let has_events = match has_table(&conn, "transcript_events") {
        Ok(present) => present,
        Err(err) => {
            warn!(
                db_path = %db_path.display(),
                error = %err,
                "Failed to probe OpenClaw transcript_events table"
            );
            return OpenClawSqliteScan {
                messages: Vec::new(),
                complete: false,
            };
        }
    };

    let db_mtime_ms = file_modified_timestamp_ms(db_path);
    let mut messages: Vec<UnifiedMessage> = Vec::new();
    let mut buffer: Vec<u8> = Vec::with_capacity(4096);
    let mut current_session: Option<String> = None;
    let mut state = OpenClawSessionState::default();
    let mut malformed_rows: usize = 0;
    let mut payload_failed = false;

    let query = transcript_events_query(&conn);
    let scan = has_events.then(|| {
        sqlite_for_each_row_on(
            &conn,
            db_path,
            &query,
            Some("OpenClaw transcript event"),
            &mut |row| {
                let session_id: String = row.get(0)?;
                let event_json =
                    transcript_event_json(row).inspect_err(|_| payload_failed = true)?;
                // Read as f64 so an INTEGER or a REAL column both decode; a row
                // that failed here would be skipped silently.
                let created_at: Option<f64> = row.get(2)?;
                let session_provider: Option<String> = row.get(3)?;
                let session_model: Option<String> = row.get(4)?;

                if current_session.as_deref() != Some(session_id.as_str()) {
                    current_session = Some(session_id.clone());
                    state = OpenClawSessionState::default();
                }

                // A row that does not decode is skipped on its own; it must not
                // end the scan, and it is not worth a warning per row.
                let Some(entry) = parse_json_line::<OpenClawEntry>(&event_json, &mut buffer) else {
                    malformed_rows += 1;
                    return Ok(());
                };

                let fallback_timestamp = created_at
                    .filter(|value| *value > 0.0)
                    .map(timestamp_secs_to_ms)
                    .unwrap_or(db_mtime_ms);
                let ctx = OpenClawEventContext {
                    session_id: &session_id,
                    fallback_timestamp,
                    session_provider: session_provider.as_deref(),
                    session_model: session_model.as_deref(),
                };
                if let Some(message) = ingest_openclaw_entry(entry, &mut state, &ctx) {
                    messages.push(message);
                }
                Ok(())
            },
        )
    });

    if malformed_rows > 0 {
        debug!(
            db_path = %db_path.display(),
            malformed_rows,
            "Skipped OpenClaw transcript rows that were not valid JSON"
        );
    }

    // The driver has already logged what went wrong under the label above;
    // do not cache a lower bound after iteration or payload decoding failed.
    let live_complete = scan.is_none_or(|scan| scan.completed()) && !payload_failed;
    let archives_complete = scan_sqlite_archives(&conn, db_path, &mut messages);
    let complete = live_complete && archives_complete;
    OpenClawSqliteScan { messages, complete }
}

fn title_statement<'a>(
    conn: &'a rusqlite::Connection,
    sql: &str,
) -> rusqlite::Result<Option<rusqlite::Statement<'a>>> {
    match conn.prepare(sql) {
        Ok(statement) => Ok(Some(statement)),
        // An older store may not have the table or title column.
        Err(
            rusqlite::Error::SqliteFailure(error, _) | rusqlite::Error::SqlInputError { error, .. },
        ) if error.code == rusqlite::ErrorCode::Unknown => Ok(None),
        Err(err) => Err(err),
    }
}

fn read_sqlite_session_titles(path: &Path, ids: HashSet<&str>) -> rusqlite::Result<SessionTitles> {
    let mut titles = SessionTitles::new();
    if ids.is_empty() {
        return Ok(titles);
    }
    let conn = open_readonly_sqlite(path)?;
    conn.busy_timeout(OPENCLAW_SQLITE_BUSY_TIMEOUT)?;
    let snapshot = conn.unchecked_transaction()?;
    // A session key survives resets. Use the current entry only for its own id
    // and the saved window name for earlier ids, never a join by session key.
    let mut current = title_statement(
        &snapshot,
        "SELECT entry_json FROM session_nodes WHERE current_session_id = ?",
    )?;
    let mut historical = title_statement(
        &snapshot,
        "SELECT display_name FROM session_windows WHERE session_id = ?",
    )?;
    for id in ids {
        if let Some(lookup) = &mut current {
            let title = lookup
                .query_row([id], |row| {
                    Ok(row
                        .get_ref(0)?
                        .as_str()
                        .ok()
                        .and_then(|entry| serde_json::from_str::<SessionNames>(entry).ok())
                        .and_then(|names| names.title()))
                })
                .optional()?;
            if let Some(title) = title {
                titles.insert(id.to_owned(), title);
                continue;
            }
        }
        if let Some(lookup) = &mut historical {
            let title = lookup
                .query_row([id], |row| {
                    Ok(row
                        .get_ref(0)?
                        .as_str()
                        .ok()
                        .map(str::trim)
                        .filter(|name| !name.is_empty())
                        .map(SharedStr::from))
                })
                .optional()?;
            if let Some(title) = title {
                titles.insert(id.to_owned(), title);
            }
        }
    }
    Ok(titles)
}

fn parse_sqlite_archive(
    payload: &[u8],
    encoding: &str,
    digest: &str,
    session_id: &str,
    fallback_timestamp: i64,
) -> std::io::Result<Vec<UnifiedMessage>> {
    if payload.len() as u64 > MAX_ARCHIVE_BYTES
        || !format!("{:x}", Sha256::digest(payload)).eq_ignore_ascii_case(digest)
    {
        return Err(std::io::Error::other(
            "invalid transcript archive size or digest",
        ));
    }
    let source: Box<dyn Read + '_> = match encoding {
        "identity" => Box::new(payload),
        "zstd" => {
            let mut decoder = zstd::stream::read::Decoder::new(payload)?;
            decoder.window_log_max(26)?;
            Box::new(decoder)
        }
        _ => {
            return Err(std::io::Error::other(
                "unsupported transcript archive encoding",
            ))
        }
    };
    let mut reader = std::io::BufReader::new(source.take(MAX_ARCHIVE_BYTES + 1));
    let ctx = OpenClawEventContext {
        session_id,
        fallback_timestamp,
        session_provider: None,
        session_model: None,
    };
    let mut state = OpenClawSessionState::default();
    let mut messages = Vec::new();
    // Stream JSON values, not physical lines: archives may retain multiline records.
    for entry in serde_json::Deserializer::from_reader(&mut reader).into_iter::<OpenClawEntry>() {
        let entry = entry.map_err(std::io::Error::other)?;
        if let Some(message) = ingest_openclaw_entry(entry, &mut state, &ctx) {
            messages.push(message);
        }
    }
    if reader.get_ref().limit() == 0 {
        return Err(std::io::Error::other(
            "decoded transcript exceeds archive limit",
        ));
    }
    Ok(messages)
}

fn scan_sqlite_archives(
    conn: &rusqlite::Connection,
    db_path: &Path,
    messages: &mut Vec<UnifiedMessage>,
) -> bool {
    match has_table(conn, "session_transcript_archives") {
        Ok(false) => return true,
        Ok(true) => {}
        Err(error) => {
            warn!(db_path = %db_path.display(), %error, "Failed to probe OpenClaw transcript archives");
            return false;
        }
    }
    let mut payload_failed = false;
    let scan = sqlite_for_each_row_on(
        conn,
        db_path,
        "SELECT session_id, encoding, archive_blob, archive_sha256, created_at
         FROM session_transcript_archives ORDER BY session_id, generation",
        Some("OpenClaw transcript archive"),
        &mut |row| {
            let parsed = (|| {
                let session_id: String = row.get(0)?;
                let encoding: String = row.get(1)?;
                let digest: String = row.get(3)?;
                let created_at: f64 = row.get(4)?;
                let value = row.get_ref(2)?;
                let payload = value.as_blob().map_err(|error| {
                    rusqlite::Error::FromSqlConversionFailure(2, value.data_type(), Box::new(error))
                })?;
                parse_sqlite_archive(
                    payload,
                    &encoding,
                    &digest,
                    &session_id,
                    timestamp_secs_to_ms(created_at),
                )
                .map_err(|error| {
                    rusqlite::Error::FromSqlConversionFailure(2, value.data_type(), Box::new(error))
                })
            })();
            match parsed {
                Ok(archive_messages) => messages.extend(archive_messages),
                Err(error) => {
                    payload_failed = true;
                    return Err(error);
                }
            }
            Ok(())
        },
    );
    scan.completed() && !payload_failed
}

/// The transcript query this store's schema supports.
///
/// Prefers the join against the current `session_windows` table, then the
/// older `sessions` table, and reads the transcript alone when neither
/// joins. Each candidate is *prepared* here, in full, and only prepared: a
/// missing table or column is the normal shape of an older store, not a
/// fault worth a warning on every scan, so the probe is silent and the
/// query that runs is the one that logs. Preparing the query itself rather
/// than a probe of the columns it needs means a schema the query cannot
/// run against falls through to the next one instead of failing the read.
fn transcript_events_query(conn: &rusqlite::Connection) -> String {
    let payload_columns = if conn
        .prepare("SELECT event_zstd, event_utf8_bytes FROM transcript_events")
        .is_ok()
    {
        "e.event_zstd, e.event_utf8_bytes"
    } else {
        "NULL, NULL"
    };
    let mut query = String::new();
    for (model_columns, join) in [
        (
            "s.model_provider, s.model",
            "LEFT JOIN session_windows s ON s.session_id = e.session_id",
        ),
        (
            "s.model_provider, s.model",
            "LEFT JOIN sessions s ON s.session_id = e.session_id",
        ),
        ("NULL, NULL", ""),
    ] {
        // Keep the text prefilter, but NULL text requires decoding the blob:
        // compressed model events must reach the same ingest path as usage.
        // ORDER BY follows the primary key and preserves per-session history.
        query = format!(
            r#"
            SELECT e.session_id, e.event_json, e.created_at, {model_columns}, {payload_columns}
            FROM transcript_events e
            {join}
            WHERE e.event_json IS NULL
               OR instr(e.event_json, '"usage"') > 0
               OR instr(e.event_json, '"model_change"') > 0
               OR instr(e.event_json, '"model-snapshot"') > 0
            ORDER BY e.session_id, e.seq
        "#
        );
        if conn.prepare(&query).is_ok() {
            break;
        }
    }
    query
}

/// Synthetic per-agent database fixtures shared by the parser, scanner and
/// lane tests. The schema is the subset of OpenClaw's `openclaw-agent-schema.sql`
/// the parser touches, spelled the way OpenClaw spells it (`STRICT`, composite
/// primary keys) so a query that works here works on the real store.
#[cfg(test)]
pub(crate) mod test_fixtures {
    use rusqlite::{params, Connection};
    use sha2::Digest;
    use std::path::Path;

    pub(crate) const AGENT_DB_SCHEMA: &str = r#"
        CREATE TABLE IF NOT EXISTS session_windows (
          session_id TEXT NOT NULL PRIMARY KEY,
          session_key TEXT NOT NULL,
          previous_session_id TEXT,
          created_at INTEGER NOT NULL,
          updated_at INTEGER NOT NULL,
          model_provider TEXT,
          model TEXT,
          agent_harness_id TEXT
        ) STRICT;
        CREATE TABLE IF NOT EXISTS transcript_events (
          session_id TEXT NOT NULL,
          seq INTEGER NOT NULL,
          event_json TEXT NOT NULL,
          created_at INTEGER NOT NULL,
          PRIMARY KEY (session_id, seq)
        ) STRICT;
        CREATE TABLE IF NOT EXISTS transcript_event_identities (
          session_id TEXT NOT NULL,
          event_id TEXT NOT NULL,
          seq INTEGER NOT NULL,
          event_type TEXT,
          parent_id TEXT,
          message_idempotency_key TEXT,
          created_at INTEGER NOT NULL,
          PRIMARY KEY (session_id, event_id)
        ) STRICT;
    "#;

    /// Create `path` with the transcript schema in WAL mode, the journal mode
    /// a running OpenClaw gateway keeps its store in.
    pub(crate) fn create_agent_db(path: &Path) -> Connection {
        create_agent_db_with_schema(path, AGENT_DB_SCHEMA)
    }

    pub(crate) fn create_compressed_agent_db(path: &Path) -> Connection {
        create_agent_db_with_schema(
            path,
            &AGENT_DB_SCHEMA.replace(
                "event_json TEXT NOT NULL,",
                "event_json TEXT, event_zstd BLOB, event_utf8_bytes INTEGER, navigation_json TEXT,",
            ),
        )
    }

    pub(crate) fn insert_archive(
        conn: &Connection,
        session_id: &str,
        generation: &str,
        transcript: &str,
        compressed: bool,
    ) {
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS session_transcript_archives (
              session_id TEXT NOT NULL, generation TEXT NOT NULL,
              encoding TEXT NOT NULL, archive_blob BLOB NOT NULL,
              archive_sha256 TEXT NOT NULL, created_at INTEGER NOT NULL,
              published_at INTEGER, PRIMARY KEY (session_id, generation)
            ) STRICT;",
        )
        .unwrap();
        let (encoding, payload) = if compressed {
            ("zstd", zstd::encode_all(transcript.as_bytes(), 0).unwrap())
        } else {
            ("identity", transcript.as_bytes().to_vec())
        };
        let digest = format!("{:x}", sha2::Sha256::digest(&payload));
        conn.execute(
            "INSERT INTO session_transcript_archives
             (session_id, generation, encoding, archive_blob, archive_sha256, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, 1756548001000)",
            params![session_id, generation, encoding, payload, digest],
        )
        .unwrap();
    }

    fn create_agent_db_with_schema(path: &Path, schema: &str) -> Connection {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        let conn = Connection::open(path).unwrap();
        let journal_mode: String = conn
            .query_row("PRAGMA journal_mode=WAL;", [], |row| row.get(0))
            .unwrap();
        assert_eq!(journal_mode.to_lowercase(), "wal");
        conn.execute_batch(schema).unwrap();
        conn
    }

    pub(crate) fn insert_compressed_event(
        conn: &Connection,
        session_id: &str,
        seq: i64,
        event_json: &str,
        created_at: i64,
    ) {
        let mut compressor = zstd::bulk::Compressor::new(1).unwrap();
        compressor.include_checksum(true).unwrap();
        let compressed = compressor.compress(event_json.as_bytes()).unwrap();
        conn.execute(
            "INSERT INTO transcript_events (session_id, seq, event_zstd, event_utf8_bytes, navigation_json, created_at)
             VALUES (?1, ?2, ?3, ?4, '{}', ?5)",
            params![session_id, seq, compressed, event_json.len() as i64, created_at],
        )
        .unwrap();
    }

    pub(crate) fn insert_session_window(
        conn: &Connection,
        session_id: &str,
        provider: Option<&str>,
        model: Option<&str>,
        agent_harness_id: Option<&str>,
    ) {
        conn.execute(
            "INSERT INTO session_windows (session_id, session_key, created_at, updated_at, model_provider, model, agent_harness_id)
             VALUES (?1, ?2, ?3, ?3, ?4, ?5, ?6)",
            params![
                session_id,
                format!("agent:main:{session_id}"),
                1_756_548_000_000_i64,
                provider,
                model,
                agent_harness_id
            ],
        )
        .unwrap();
    }

    pub(crate) fn insert_event(
        conn: &Connection,
        session_id: &str,
        seq: i64,
        event_json: &str,
        created_at: i64,
    ) {
        conn.execute(
            "INSERT INTO transcript_events (session_id, seq, event_json, created_at) VALUES (?1, ?2, ?3, ?4)",
            params![session_id, seq, event_json, created_at],
        )
        .unwrap();
        if let Ok(value) = serde_json::from_str::<serde_json::Value>(event_json) {
            if let Some(event_id) = value.get("id").and_then(|id| id.as_str()) {
                conn.execute(
                    "INSERT OR IGNORE INTO transcript_event_identities (session_id, event_id, seq, event_type, created_at) VALUES (?1, ?2, ?3, ?4, ?5)",
                    params![
                        session_id,
                        event_id,
                        seq,
                        value.get("type").and_then(|kind| kind.as_str()),
                        created_at
                    ],
                )
                .unwrap();
            }
        }
    }

    /// The first row of every transcript: the session header.
    pub(crate) fn header_event(session_id: &str) -> String {
        format!(
            r#"{{"type":"session","version":3,"id":"{session_id}","timestamp":"2026-08-30T10:00:00.000Z","cwd":"/tmp"}}"#
        )
    }

    pub(crate) fn user_event(id: &str, text: &str) -> String {
        format!(
            r#"{{"type":"message","id":"{id}","parentId":null,"timestamp":"2026-08-30T10:00:00.500Z","message":{{"role":"user","content":[{{"type":"text","text":"{text}"}}],"timestamp":1756548000500}}}}"#
        )
    }

    /// An assistant event with the usage block current OpenClaw writes,
    /// including provider/model on the message itself.
    pub(crate) fn assistant_event(
        id: &str,
        provider: &str,
        model: &str,
        usage_json: &str,
        timestamp_ms: i64,
    ) -> String {
        format!(
            r#"{{"type":"message","id":"{id}","parentId":"u1","timestamp":"2026-08-30T10:00:01.000Z","message":{{"role":"assistant","content":[{{"type":"text","text":"ok"}}],"api":"anthropic-messages","provider":"{provider}","model":"{model}","usage":{usage_json},"stopReason":"stop","timestamp":{timestamp_ms}}}}}"#
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::File;
    use std::io::Write;
    use tempfile::TempDir;

    #[test]
    fn sqlite_archives_read_identity_zstd_and_archive_only_stores() {
        use test_fixtures::*;
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("openclaw-agent.sqlite");
        let conn = create_compressed_agent_db(&path);
        let model = r#"{"type":"model_change","provider":"openai","modelId":"gpt-4.1"}"#;
        let event = r#"{"type":"message","id":"archived","message":{"role":"assistant","usage":{"input":12,"output":3},"timestamp":1756548001000}}"#;
        let archive = format!("{}\n{model}\n{event}\n", header_event("old-session"));
        insert_archive(&conn, "old-session", "plain", &archive, false);
        let multiline = serde_json::to_string_pretty(
            &serde_json::from_str::<serde_json::Value>(event).unwrap(),
        )
        .unwrap();
        insert_archive(
            &conn,
            "old-session",
            "compressed",
            &format!("{model}\n{multiline}"),
            true,
        );
        // Routing for the live window must not relabel historical usage.
        conn.execute("INSERT INTO session_windows (session_id, session_key, created_at, updated_at, model_provider, model) VALUES ('old-session', 'key', 1, 1, 'other', 'wrong-model')", []).unwrap();
        conn.execute_batch("DROP TABLE transcript_events;").unwrap();
        let scan = scan_openclaw_sqlite(&path);
        assert!(scan.complete);
        assert_eq!(scan.messages.len(), 2);
        assert_eq!(scan.messages[0].session_id, "old-session");
        assert_eq!(scan.messages[0].model_id, "gpt-4.1");
        assert_eq!(scan.messages[0].tokens.input, 12);
        assert_eq!(scan.messages[0].dedup_key, scan.messages[1].dedup_key);
    }

    #[test]
    fn sqlite_bad_archives_preserve_good_rows_but_are_not_cacheable() {
        use test_fixtures::*;
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("openclaw-agent.sqlite");
        let conn = create_agent_db(&path);
        let good = assistant_event(
            "good",
            "openai",
            "gpt-4.1",
            r#"{"input":5,"output":2}"#,
            1756548001000,
        );
        insert_event(&conn, "live", 0, &good, 1756548001000);
        insert_archive(&conn, "archive", "bad-hash", &good, false);
        insert_archive(&conn, "archive", "bad-json", "not JSON", true);
        insert_archive(&conn, "archive", "bad-zstd", "not zstd", false);
        insert_archive(&conn, "archive", "good", &good, true);
        conn.execute("UPDATE session_transcript_archives SET archive_sha256 = ?1 WHERE generation = 'bad-hash'", ["0".repeat(64)]).unwrap();
        conn.execute("UPDATE session_transcript_archives SET encoding = 'zstd' WHERE generation = 'bad-zstd'", []).unwrap();
        let scan = scan_openclaw_sqlite(&path);
        assert!(!scan.complete);
        assert_eq!(scan.messages.len(), 2);
        assert!(scan
            .messages
            .iter()
            .all(|message| message.tokens.input == 5));
    }

    #[test]
    fn sqlite_archive_row_conversion_failures_are_not_cacheable() {
        use test_fixtures::*;
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("openclaw-agent.sqlite");
        let conn = create_agent_db(&path);
        // Older or damaged stores need not enforce the current STRICT schema.
        conn.execute_batch(
            "CREATE TABLE session_transcript_archives (
            session_id, generation, encoding, archive_blob, archive_sha256, created_at
        );
        INSERT INTO session_transcript_archives VALUES (NULL, 'bad', 'identity', X'7B7D', '', 0);",
        )
        .unwrap();
        let good = assistant_event(
            "good",
            "openai",
            "gpt-4.1",
            r#"{"input":5,"output":2}"#,
            1756548001000,
        );
        insert_archive(&conn, "archive", "good", &good, false);
        let scan = scan_openclaw_sqlite(&path);
        assert!(!scan.complete);
        assert_eq!(scan.messages.len(), 1);
    }

    #[test]
    fn sqlite_archive_decoder_rejects_unbounded_or_unknown_payloads() {
        let payload = b"{}\n";
        let digest = format!("{:x}", Sha256::digest(payload));
        assert!(parse_sqlite_archive(payload, "gzip", &digest, "s", 0).is_err());
        // Reject oversized stored payloads before hashing or decoding them.
        let oversized = vec![b' '; MAX_ARCHIVE_BYTES as usize + 1];
        assert!(parse_sqlite_archive(&oversized, "identity", "", "s", 0).is_err());
    }

    fn create_test_session(dir: &TempDir, filename: &str, content: &str) -> String {
        let path = dir.path().join(filename);
        let mut file = File::create(&path).unwrap();
        file.write_all(content.as_bytes()).unwrap();
        path.to_string_lossy().to_string()
    }

    #[test]
    fn compressed_archives_preserve_transcript_usage_and_session_identity() {
        let dir = TempDir::new().unwrap();
        let content = concat!(
            "\u{feff}{\"type\":\"model_change\",\"provider\":\"anthropic\",\"modelId\":\"claude-sonnet-4-6\"}\r\n",
            "\ninvalid json\n",
            "{\"type\":\"message\",\"message\":{\"role\":\"assistant\",\"usage\":{\"input\":100,\"output\":50,\"cacheRead\":200,\"cacheWrite\":10,\"cost\":{\"total\":0.05}},\"timestamp\":1788566869012}}\n",
        );
        let plain = create_test_session(&dir, "session.jsonl", content);
        let expected = parse_openclaw_transcript(Path::new(&plain));
        assert_eq!(expected.len(), 1);

        for filename in [
            "session.jsonl.zst",
            "session.jsonl.deleted.2026-09-05T00-00-00.000Z.nonce.zst",
            "session.jsonl.reset.2026-09-05T00-00-00.000Z.nonce.zst",
        ] {
            let path = dir.path().join(filename);
            std::fs::write(&path, zstd::encode_all(content.as_bytes(), 0).unwrap()).unwrap();
            assert_eq!(parse_openclaw_transcript(&path), expected, "{filename}");
        }
    }

    #[test]
    fn compressed_archive_enforces_decoded_limit() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("session.jsonl.zst");
        std::fs::write(&path, zstd::encode_all(&b"12345\n"[..], 0).unwrap()).unwrap();
        let mut lines = Vec::new();
        assert!(for_each_archive_line(&path, 6, |_idx, line| lines.push(line.to_string())).is_ok());
        assert_eq!(lines, vec!["12345"]);
        assert!(for_each_archive_line(&path, 4, |_idx, _line| ()).is_err());
    }

    #[test]
    fn invalid_or_truncated_compressed_archive_does_not_emit_partial_usage() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("session.jsonl.deleted.timestamp.zst");
        let content = br#"{"type":"message","message":{"role":"assistant","model":"example","usage":{"input":100},"timestamp":1700000000000}}"#;
        let mut bytes = zstd::encode_all(&content[..], 0).unwrap();
        bytes.pop();
        std::fs::write(&path, bytes).unwrap();
        assert!(parse_openclaw_transcript(&path).is_empty());
        std::fs::write(&path, b"not a zstd stream").unwrap();
        assert!(parse_openclaw_transcript(&path).is_empty());
    }

    #[test]
    fn test_parse_openclaw_session_with_model_change() {
        let dir = TempDir::new().unwrap();
        let content = r#"{"type":"model_change","id":"abc","provider":"openai-codex","modelId":"gpt-5.2"}
{"type":"message","id":"msg1","message":{"role":"assistant","content":[],"usage":{"input":100,"output":50,"cacheRead":200,"totalTokens":350,"cost":{"total":0.05}},"timestamp":1700000000000}}"#;

        let session_path = create_test_session(&dir, "session.jsonl", content);
        let messages = parse_openclaw_session(Path::new(&session_path), "test-session");

        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].model_id, "gpt-5.2");
        assert_eq!(messages[0].provider_id, "openai-codex");
        assert_eq!(messages[0].tokens.input, 100);
        assert_eq!(messages[0].tokens.output, 50);
        assert_eq!(messages[0].tokens.cache_read, 200);
        assert_eq!(messages[0].cost, 0.05);
    }

    #[test]
    fn test_parse_openclaw_session_user_messages_ignored() {
        let dir = TempDir::new().unwrap();
        let content = r#"{"type":"model_change","provider":"anthropic","modelId":"claude-3.5-sonnet"}
{"type":"message","id":"msg1","message":{"role":"user","content":[{"type":"text","text":"hello"}]}}
{"type":"message","id":"msg2","message":{"role":"assistant","content":[],"usage":{"input":50,"output":25},"timestamp":1700000000000}}"#;

        let session_path = create_test_session(&dir, "session.jsonl", content);
        let messages = parse_openclaw_session(Path::new(&session_path), "test-session");

        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].tokens.input, 50);
    }

    #[test]
    fn test_parse_openclaw_session_no_model_change() {
        let dir = TempDir::new().unwrap();
        let content = r#"{"type":"message","id":"msg1","message":{"role":"assistant","content":[],"usage":{"input":100,"output":50},"timestamp":1700000000000}}"#;

        let session_path = create_test_session(&dir, "session.jsonl", content);
        let messages = parse_openclaw_session(Path::new(&session_path), "test-session");

        assert_eq!(messages.len(), 0);
    }

    #[test]
    fn test_parse_openclaw_transcript_derives_session_id_from_filename() {
        let dir = TempDir::new().unwrap();
        let content = r#"{"type":"model_change","provider":"openai-codex","modelId":"gpt-5.2"}
{"type":"message","id":"msg1","message":{"role":"assistant","content":[],"usage":{"input":10,"output":5,"cacheRead":0,"cacheWrite":0},"timestamp":1700000000000}}"#;

        let session_path = create_test_session(&dir, "my-session-123.jsonl", content);
        let messages = parse_openclaw_transcript(Path::new(&session_path));

        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].session_id, "my-session-123");
        assert_eq!(messages[0].model_id, "gpt-5.2");
        assert_eq!(messages[0].provider_id, "openai-codex");
        assert_eq!(messages[0].tokens.input, 10);
        assert_eq!(messages[0].tokens.output, 5);
    }

    #[test]
    fn test_parse_openclaw_transcript_derives_session_id_from_archived_filename() {
        let dir = TempDir::new().unwrap();
        let content = r#"{"type":"model_change","provider":"openai-codex","modelId":"gpt-5.2"}
{"type":"message","id":"msg1","message":{"role":"assistant","content":[],"usage":{"input":10,"output":5,"cacheRead":0,"cacheWrite":0},"timestamp":1700000000000}}"#;

        let session_path =
            create_test_session(&dir, "my-session-123.jsonl.deleted.1700000000000", content);
        let messages = parse_openclaw_transcript(Path::new(&session_path));

        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].session_id, "my-session-123");
        assert_eq!(messages[0].model_id, "gpt-5.2");
        assert_eq!(messages[0].provider_id, "openai-codex");
        assert_eq!(messages[0].tokens.input, 10);
        assert_eq!(messages[0].tokens.output, 5);
    }

    #[test]
    fn test_parse_openclaw_transcript_derives_session_id_from_reset_filename() {
        let dir = TempDir::new().unwrap();
        let content = r#"{"type":"model_change","provider":"anthropic","modelId":"claude-opus-4-6"}
{"type":"message","id":"msg1","message":{"role":"assistant","content":[],"usage":{"input":10,"output":5,"cacheRead":1,"cacheWrite":2},"timestamp":1700000000000}}"#;

        let session_path = create_test_session(
            &dir,
            "my-session-123.jsonl.reset.2026-03-20T06-34-44.520Z",
            content,
        );
        let messages = parse_openclaw_transcript(Path::new(&session_path));

        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].session_id, "my-session-123");
        assert_eq!(messages[0].model_id, "claude-opus-4-6");
        assert_eq!(messages[0].provider_id, "anthropic");
    }

    #[test]
    fn test_parse_openclaw_transcript_derives_session_id_from_doctor_backup_filename() {
        let dir = TempDir::new().unwrap();
        let content = r#"{"type":"model_change","provider":"openai-codex","modelId":"gpt-5.4"}
{"type":"message","id":"msg1","message":{"role":"assistant","content":[],"usage":{"input":10,"output":5},"timestamp":1700000000000}}"#;

        let session_path = create_test_session(
            &dir,
            "my-session-123.jsonl.pre-doctor-openai-codex-repair-2026-07-01T15-35-38-171Z.bak",
            content,
        );
        let messages = parse_openclaw_transcript(Path::new(&session_path));

        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].session_id, "my-session-123");
        assert_eq!(messages[0].provider_id, "openai-codex");
    }

    #[test]
    fn test_parse_openclaw_transcript_derives_session_id_from_import_archive_filename() {
        // `openclaw doctor` parks legacy JSONL it did not import under
        // `session-sqlite-import-archive/archive-tier.<session id>.jsonl
        // .imported-<ts>`. Those files are the only record of their sessions
        // and must report OpenClaw's session id, not the archived spelling.
        // An imported transcript is archived under its session key instead
        // and keeps that spelling: its events are in SQLite and the copy
        // dedups away. Outside that directory nothing is stripped.
        let dir = TempDir::new().unwrap();
        let content = r#"{"type":"message","id":"msg1","message":{"role":"assistant","content":[],"provider":"openai","model":"gpt-5.4","usage":{"input":10,"output":5},"timestamp":1700000000000}}"#;
        let archive = dir
            .path()
            .join("agents/main")
            .join(OPENCLAW_IMPORT_ARCHIVE_DIRNAME);
        std::fs::create_dir_all(&archive).unwrap();
        let session_id_for = |path: &Path| {
            std::fs::write(path, content).unwrap();
            let messages = parse_openclaw_transcript(path);
            assert_eq!(messages.len(), 1, "{}", path.display());
            messages[0].session_id.clone()
        };

        assert_eq!(
            session_id_for(&archive.join(
                "archive-tier.3139ce31-e15e-4f1b-a4b0-350a525f4331.jsonl.imported-1788148544385"
            )),
            "3139ce31-e15e-4f1b-a4b0-350a525f4331"
        );
        assert_eq!(
            session_id_for(&archive.join(
                "archive-tier.9256de27-418e-433a-b7b2-6476122a9873-topic-1788148540679.jsonl.imported-1788148544385.1"
            )),
            "9256de27-418e-433a-b7b2-6476122a9873-topic-1788148540679"
        );
        assert_eq!(
            session_id_for(&archive.join(
                "agent_mini_main_heartbeat.7b0e5fab-cce5-4c23-986b-8fd8e49e7c2c.jsonl.imported-1788148544385"
            )),
            "agent_mini_main_heartbeat.7b0e5fab-cce5-4c23-986b-8fd8e49e7c2c"
        );
        // The key alone is not a session.
        assert_eq!(
            session_id_for(&archive.join("archive-tier..jsonl.imported-1788148544385")),
            "archive-tier."
        );
        let sessions = dir.path().join("agents/main/sessions");
        std::fs::create_dir_all(&sessions).unwrap();
        assert_eq!(
            session_id_for(&sessions.join("archive-tier.abc.jsonl")),
            "archive-tier.abc"
        );
    }

    #[test]
    fn test_parse_openclaw_session_model_snapshot_updates_current_model() {
        let dir = TempDir::new().unwrap();
        let content = r#"{"type":"custom","customType":"model-snapshot","data":{"provider":"anthropic","modelId":"claude-opus-4-6"}}
{"type":"message","id":"msg1","message":{"role":"assistant","content":[],"usage":{"input":100,"output":50,"cacheRead":25,"cacheWrite":10},"timestamp":1700000000000}}"#;

        let session_path = create_test_session(&dir, "session.jsonl", content);
        let messages = parse_openclaw_session(Path::new(&session_path), "test-session");

        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].model_id, "claude-opus-4-6");
        assert_eq!(messages[0].provider_id, "anthropic");
        assert_eq!(messages[0].tokens.input, 100);
        assert_eq!(messages[0].tokens.output, 50);
        assert_eq!(messages[0].tokens.cache_read, 25);
        assert_eq!(messages[0].tokens.cache_write, 10);
    }

    #[test]
    fn test_parse_openclaw_session_embedded_model_provider_without_model_change() {
        let dir = TempDir::new().unwrap();
        let content = r#"{"type":"message","id":"msg1","message":{"role":"assistant","provider":"anthropic","model":"claude-sonnet-4-6","content":[],"usage":{"input":100,"output":50,"cacheRead":20,"cacheWrite":5},"timestamp":1700000000000}}"#;

        let session_path = create_test_session(&dir, "session.jsonl", content);
        let messages = parse_openclaw_session(Path::new(&session_path), "test-session");

        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].model_id, "claude-sonnet-4-6");
        assert_eq!(messages[0].provider_id, "anthropic");
        assert_eq!(messages[0].tokens.input, 100);
        assert_eq!(messages[0].tokens.output, 50);
        assert_eq!(messages[0].tokens.cache_read, 20);
        assert_eq!(messages[0].tokens.cache_write, 5);
    }

    #[test]
    fn test_parse_openclaw_session_preserves_unknown_provider_fallback() {
        let dir = TempDir::new().unwrap();
        let content = r#"{"type":"model_change","modelId":"claude-sonnet-4-6"}
{"type":"message","id":"msg1","message":{"role":"assistant","content":[],"usage":{"input":10,"output":5},"timestamp":1700000000000}}"#;

        let session_path = create_test_session(&dir, "session.jsonl", content);
        let messages = parse_openclaw_session(Path::new(&session_path), "test-session");

        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].model_id, "claude-sonnet-4-6");
        assert_eq!(messages[0].provider_id, "unknown");
    }

    #[test]
    fn test_parse_openclaw_session_empty_embedded_values_fall_back_to_current_model_state() {
        let dir = TempDir::new().unwrap();
        let content = r#"{"type":"model_change","provider":"anthropic","modelId":"claude-opus-4-6"}
{"type":"message","id":"msg1","message":{"role":"assistant","provider":"","model":"","content":[],"usage":{"input":10,"output":5},"timestamp":1700000000000}}"#;

        let session_path = create_test_session(&dir, "session.jsonl", content);
        let messages = parse_openclaw_session(Path::new(&session_path), "test-session");

        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].model_id, "claude-opus-4-6");
        assert_eq!(messages[0].provider_id, "anthropic");
    }

    fn create_test_index(dir: &TempDir, content: &str) -> PathBuf {
        let index_path = dir.path().join("sessions.json");
        let mut file = File::create(&index_path).unwrap();
        file.write_all(content.as_bytes()).unwrap();
        index_path
    }

    #[test]
    fn test_parse_openclaw_index_absolute_session_file() {
        let dir = TempDir::new().unwrap();

        let session_content = r#"{"type":"model_change","provider":"anthropic","modelId":"claude-3.5-sonnet"}
{"type":"message","id":"msg1","message":{"role":"assistant","content":[],"usage":{"input":100,"output":50,"cacheRead":0,"cacheWrite":0},"timestamp":1700000000000}}"#;
        let session_path = create_test_session(&dir, "session-abc.jsonl", session_content);

        let index_content = format!(
            r#"{{
            "agent:main:main": {{
                "sessionId": "abc-123",
                "sessionFile": "{}"
            }}
        }}"#,
            session_path.replace('\\', "\\\\")
        );
        let index_path = create_test_index(&dir, &index_content);

        let messages = parse_openclaw_index(&index_path);
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].model_id, "claude-3.5-sonnet");
        assert_eq!(messages[0].session_id, "abc-123");
    }

    #[test]
    fn test_parse_openclaw_index_relative_session_file() {
        let dir = TempDir::new().unwrap();

        let session_content = r#"{"type":"model_change","provider":"anthropic","modelId":"claude-3.5-sonnet"}
{"type":"message","id":"msg1","message":{"role":"assistant","content":[],"usage":{"input":100,"output":50,"cacheRead":0,"cacheWrite":0},"timestamp":1700000000000}}"#;
        create_test_session(&dir, "session-relative.jsonl", session_content);

        let index_content = r#"{
            "agent:main:main": {
                "sessionId": "relative-123",
                "sessionFile": "session-relative.jsonl"
            }
        }"#;
        let index_path = create_test_index(&dir, index_content);

        let messages = parse_openclaw_index(&index_path);
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].model_id, "claude-3.5-sonnet");
        assert_eq!(messages[0].session_id, "relative-123");
    }

    #[test]
    fn test_parse_openclaw_index_missing_session_file_fallback() {
        let dir = TempDir::new().unwrap();

        let session_content = r#"{"type":"model_change","provider":"anthropic","modelId":"claude-3.5-sonnet"}
{"type":"message","id":"msg1","message":{"role":"assistant","content":[],"usage":{"input":100,"output":50,"cacheRead":0,"cacheWrite":0},"timestamp":1700000000000}}"#;
        create_test_session(&dir, "fallback-123.jsonl", session_content);

        let index_content = r#"{
            "agent:main:main": {
                "sessionId": "fallback-123"
            }
        }"#;
        let index_path = create_test_index(&dir, index_content);

        let messages = parse_openclaw_index(&index_path);
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].model_id, "claude-3.5-sonnet");
        assert_eq!(messages[0].session_id, "fallback-123");
    }
    // ---- SQLite transcript store ------------------------------------------------

    use super::test_fixtures::{
        assistant_event, create_agent_db, create_compressed_agent_db, header_event,
        insert_compressed_event, insert_event, insert_session_window, user_event,
    };

    const USAGE_FULL: &str = r#"{"input":100,"output":50,"cacheRead":200,"cacheWrite":10,"reasoningTokens":20,"totalTokens":360,"cost":{"input":0.001,"output":0.002,"cacheRead":0.0005,"cacheWrite":0.0001,"total":0.0036}}"#;

    #[test]
    fn sqlite_compressed_payloads_preserve_usage_and_model_history() {
        let dir = TempDir::new().unwrap();
        let events = [
            r#"{"type":"model_change","provider":"openai","modelId":"gpt-4.1"}"#.to_string(),
            assistant_event("a1", "", "", USAGE_FULL, 1_756_548_001_000),
            r#"{"type":"custom","customType":"model-snapshot","data":{"provider":"anthropic","modelId":"claude-sonnet-4-6"}}"#.to_string(),
            assistant_event("a2", "", "", USAGE_FULL, 1_756_548_002_000).replace("\"ok\"", &format!("\"{}\"", "こんにちは🦊".repeat(200))),
            user_event("u1", "ignored"),
            r#"{"type":"message","message":{"role":"toolResult","usage":{"input":999}}}"#.to_string(),
            r#"{"type":"message","message":{"role":"assistant","api":"openclaw-transcript","usage":{"input":999}}}"#.to_string(),
        ];
        let jsonl = dir.path().join("sess-a.jsonl");
        std::fs::write(&jsonl, events.join("\n")).unwrap();
        let expected = parse_openclaw_transcript(&jsonl);
        assert_eq!(expected.len(), 2);
        assert_eq!(expected[0].model_id, "gpt-4.1");
        assert_eq!(expected[1].model_id, "claude-sonnet-4-6");

        // Storage encoding and session-table availability are independent.
        for table in ["session_windows", "sessions", "missing", "missing_columns"] {
            for encoding in ["identity", "mixed", "compressed"] {
                let path = dir.path().join(format!("{table}-{encoding}.sqlite"));
                let conn = create_compressed_agent_db(&path);
                insert_session_window(&conn, "sess-a", Some("openai"), Some("gpt-4.1-mini"), None);
                match table {
                    "sessions" => conn
                        .execute_batch("ALTER TABLE session_windows RENAME TO sessions;")
                        .unwrap(),
                    "missing" => conn.execute_batch("DROP TABLE session_windows;").unwrap(),
                    "missing_columns" => conn
                        .execute_batch("ALTER TABLE session_windows DROP COLUMN model;")
                        .unwrap(),
                    _ => {}
                }
                for (seq, event) in events.iter().enumerate() {
                    let insert =
                        if encoding == "compressed" || (encoding == "mixed" && seq % 2 == 0) {
                            insert_compressed_event
                        } else {
                            insert_event
                        };
                    insert(&conn, "sess-a", seq as i64, event, 1_756_548_000_000);
                }
                drop(conn);
                let scan = scan_openclaw_sqlite(&path);
                assert!(scan.complete, "{table}/{encoding}");
                assert_eq!(scan.messages, expected, "{table}/{encoding}");
            }
        }
    }

    #[test]
    fn sqlite_invalid_compressed_payloads_skip_only_the_bad_row_without_caching() {
        let dir = TempDir::new().unwrap();
        let event = assistant_event("a1", "openai", "gpt-4.1", USAGE_FULL, 1_756_548_001_000);
        let mut compressor = zstd::bulk::Compressor::new(1).unwrap();
        compressor.include_checksum(true).unwrap();
        let compressed = compressor.compress(event.as_bytes()).unwrap();
        let mut bad_checksum = compressed.clone();
        *bad_checksum.last_mut().unwrap() ^= 1;
        let invalid_utf8 = compressor.compress(&[0xff]).unwrap();
        let oversized = compressor
            .compress(&vec![b' '; 4 * 1024 * 1024 + 1])
            .unwrap();
        for (label, payload, raw_bytes) in [
            ("corrupt", b"not zstd".to_vec(), event.len() as i64),
            (
                "truncated",
                compressed[..compressed.len() - 1].to_vec(),
                event.len() as i64,
            ),
            ("checksum", bad_checksum, event.len() as i64),
            ("too_short", compressed.clone(), event.len() as i64 - 1),
            ("too_long", compressed.clone(), event.len() as i64 + 1),
            ("zero_length", compressed.clone(), 0),
            ("negative_length", compressed.clone(), -1),
            ("large_length", compressed, 4 * 1024 * 1024 + 1),
            ("large_expansion", oversized, 4 * 1024 * 1024),
            ("large_blob", vec![0; 4 * 1024 * 1024 + 1], 1),
            ("empty_blob", vec![], 1),
            ("invalid_utf8", invalid_utf8, 1),
        ] {
            let path = dir.path().join(format!("{label}.sqlite"));
            // Omit the producer's CHECK constraints to exercise damaged stores.
            let conn = create_compressed_agent_db(&path);
            insert_event(&conn, "sess-a", 0, &event, 1_756_548_001_000);
            conn.execute(
                "INSERT INTO transcript_events (session_id, seq, event_zstd, event_utf8_bytes, created_at) VALUES ('sess-a', 1, ?1, ?2, 1756548001000)",
                rusqlite::params![payload, raw_bytes],
            ).unwrap();
            insert_compressed_event(
                &conn,
                "sess-a",
                2,
                &event.replace("a1", "a2"),
                1_756_548_001_000,
            );
            drop(conn);
            let scan = scan_openclaw_sqlite(&path);
            assert_eq!(scan.messages.len(), 2, "{label}");
            assert!(
                !scan.complete,
                "{label}: an undecoded payload must not be cached"
            );
        }
    }

    #[test]
    fn sqlite_compressed_payloads_keep_timestamp_fallback_and_skip_malformed_json() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("agent.sqlite");
        let conn = create_compressed_agent_db(&path);
        insert_session_window(&conn, "sess-a", Some("openai"), Some("gpt-4.1"), None);
        insert_compressed_event(&conn, "sess-a", 0, "not JSON", 1);
        insert_compressed_event(
            &conn,
            "sess-a",
            1,
            r#"{"type":"message","id":"a1","message":{"role":"assistant","usage":{"input":100,"output":20}}}"#,
            1_756_548_001,
        );
        drop(conn);
        let scan = scan_openclaw_sqlite(&path);
        assert!(scan.complete);
        assert_eq!(scan.messages.len(), 1);
        assert_eq!(scan.messages[0].timestamp, 1_756_548_001_000);
        assert_eq!(scan.messages[0].model_id, "gpt-4.1");
        assert_eq!(
            scan.messages[0].dedup_key.as_deref(),
            Some("openclaw:a1:100:20")
        );
    }

    #[test]
    fn test_parse_openclaw_sqlite_parses_assistant_usage_fields() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("agent").join("openclaw-agent.sqlite");
        let conn = create_agent_db(&db_path);
        insert_session_window(
            &conn,
            "sess-a",
            Some("anthropic"),
            Some("claude-opus-4-6"),
            Some("openclaw"),
        );
        insert_event(
            &conn,
            "sess-a",
            0,
            &header_event("sess-a"),
            1_756_548_000_000,
        );
        insert_event(
            &conn,
            "sess-a",
            1,
            &user_event("u1", "hello"),
            1_756_548_000_500,
        );
        insert_event(
            &conn,
            "sess-a",
            2,
            &assistant_event(
                "a1",
                "anthropic",
                "claude-opus-4-6",
                USAGE_FULL,
                1_756_548_001_000,
            ),
            1_756_548_001_000,
        );
        drop(conn);

        let messages = parse_openclaw_sqlite(&db_path);
        assert_eq!(messages.len(), 1);
        let message = &messages[0];
        assert_eq!(message.client, "openclaw");
        assert_eq!(message.session_id, "sess-a");
        assert_eq!(message.provider_id, "anthropic");
        assert_eq!(message.model_id, "claude-opus-4-6");
        assert_eq!(message.timestamp, 1_756_548_001_000);
        assert_eq!(message.tokens.input, 100);
        // `reasoningTokens` is a subset of `output`, so it is moved out of it.
        assert_eq!(message.tokens.output, 30);
        assert_eq!(message.tokens.reasoning, 20);
        assert_eq!(message.tokens.cache_read, 200);
        assert_eq!(message.tokens.cache_write, 10);
        assert_eq!(message.cost, 0.0036);
        assert_eq!(
            message.dedup_key.as_deref(),
            Some("openclaw:a1:1756548001000:100:30")
        );
    }

    #[test]
    fn test_parse_openclaw_sqlite_ignores_user_and_tool_result_events() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("openclaw-agent.sqlite");
        let conn = create_agent_db(&db_path);
        insert_session_window(
            &conn,
            "sess-a",
            Some("anthropic"),
            Some("claude-opus-4-6"),
            None,
        );
        insert_event(&conn, "sess-a", 0, &header_event("sess-a"), 1);
        // A user prompt that happens to quote a usage block must not count.
        insert_event(
            &conn,
            "sess-a",
            1,
            r#"{"type":"message","id":"u1","message":{"role":"user","content":[{"type":"text","text":"paste: {\"usage\":{\"input\":9,\"output\":9}}"}],"usage":{"input":9,"output":9},"timestamp":1756548000500}}"#,
            1_756_548_000_500,
        );
        insert_event(
            &conn,
            "sess-a",
            2,
            r#"{"type":"message","id":"t1","message":{"role":"toolResult","toolCallId":"call_1","toolName":"read","content":[{"type":"text","text":"file body"}],"usage":{"input":5,"output":5},"timestamp":1756548000700}}"#,
            1_756_548_000_700,
        );
        insert_event(
            &conn,
            "sess-a",
            3,
            &assistant_event(
                "a1",
                "anthropic",
                "claude-opus-4-6",
                r#"{"input":10,"output":5}"#,
                1_756_548_001_000,
            ),
            1_756_548_001_000,
        );
        // An assistant event without usage carries nothing to count.
        insert_event(
            &conn,
            "sess-a",
            4,
            r#"{"type":"message","id":"a2","message":{"role":"assistant","content":[],"provider":"anthropic","model":"claude-opus-4-6","timestamp":1756548002000}}"#,
            1_756_548_002_000,
        );
        drop(conn);

        let messages = parse_openclaw_sqlite(&db_path);
        assert_eq!(messages.len(), 1);
        assert_eq!(
            messages[0].dedup_key.as_deref(),
            Some("openclaw:a1:1756548001000:10:5")
        );
        assert_eq!(messages[0].tokens.input, 10);
    }

    #[test]
    fn test_parse_openclaw_sqlite_skips_malformed_rows_and_keeps_the_rest() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("openclaw-agent.sqlite");
        let conn = create_agent_db(&db_path);
        insert_session_window(
            &conn,
            "sess-a",
            Some("anthropic"),
            Some("claude-opus-4-6"),
            None,
        );
        insert_event(
            &conn,
            "sess-a",
            0,
            &assistant_event(
                "a1",
                "anthropic",
                "claude-opus-4-6",
                r#"{"input":1,"output":1}"#,
                1_756_548_001_000,
            ),
            1_756_548_001_000,
        );
        insert_event(
            &conn,
            "sess-a",
            1,
            r#"{"type":"message","id":"broken","message":{"role":"assistant","usage":{"input":"#,
            1_756_548_001_500,
        );
        insert_event(
            &conn,
            "sess-a",
            2,
            "not json at all \"usage\"",
            1_756_548_001_600,
        );
        insert_event(
            &conn,
            "sess-a",
            3,
            &assistant_event(
                "a3",
                "anthropic",
                "claude-opus-4-6",
                r#"{"input":2,"output":2}"#,
                1_756_548_002_000,
            ),
            1_756_548_002_000,
        );
        drop(conn);

        let messages = parse_openclaw_sqlite(&db_path);
        assert_eq!(messages.len(), 2);
        assert_eq!(
            messages[0].dedup_key.as_deref(),
            Some("openclaw:a1:1756548001000:1:1")
        );
        assert_eq!(
            messages[1].dedup_key.as_deref(),
            Some("openclaw:a3:1756548002000:2:2")
        );
    }

    #[test]
    fn test_parse_openclaw_sqlite_tolerates_missing_database_and_tables() {
        let dir = TempDir::new().unwrap();

        // No file at all.
        assert!(parse_openclaw_sqlite(&dir.path().join("missing.sqlite")).is_empty());

        // A database from before transcripts moved into SQLite: auth tables
        // only, no transcript_events.
        let old_db = dir.path().join("old.sqlite");
        let conn = rusqlite::Connection::open(&old_db).unwrap();
        conn.execute_batch(
            "CREATE TABLE auth_profile_store (profile_id TEXT PRIMARY KEY, payload TEXT NOT NULL);",
        )
        .unwrap();
        drop(conn);
        assert!(parse_openclaw_sqlite(&old_db).is_empty());

        // Not a SQLite file.
        let garbage = dir.path().join("garbage.sqlite");
        std::fs::write(&garbage, b"this is not a database").unwrap();
        assert!(parse_openclaw_sqlite(&garbage).is_empty());
    }

    #[test]
    fn test_parse_openclaw_sqlite_reads_older_sessions_table_and_bare_transcripts() {
        let dir = TempDir::new().unwrap();

        // Pre-`session_windows` schema: the session rows lived in `sessions`.
        let sessions_db = dir.path().join("sessions-schema.sqlite");
        let conn = rusqlite::Connection::open(&sessions_db).unwrap();
        conn.execute_batch(
            "CREATE TABLE sessions (session_id TEXT PRIMARY KEY, session_key TEXT NOT NULL, model_provider TEXT, model TEXT);
             CREATE TABLE transcript_events (session_id TEXT NOT NULL, seq INTEGER NOT NULL, event_json TEXT NOT NULL, created_at INTEGER NOT NULL, PRIMARY KEY (session_id, seq));",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO sessions VALUES ('sess-old', 'agent:main:main', 'openai', 'gpt-5.2')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO transcript_events VALUES ('sess-old', 0, ?1, 1756548001000)",
            rusqlite::params![
                r#"{"type":"message","id":"a1","message":{"role":"assistant","content":[],"usage":{"input":7,"output":3},"timestamp":1756548001000}}"#
            ],
        )
        .unwrap();
        drop(conn);
        let messages = parse_openclaw_sqlite(&sessions_db);
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].provider_id, "openai");
        assert_eq!(messages[0].model_id, "gpt-5.2");

        // No session table at all: the transcript alone still parses, and a
        // message that names its own model keeps the legacy `unknown`
        // provider fallback.
        let bare_db = dir.path().join("bare.sqlite");
        let conn = rusqlite::Connection::open(&bare_db).unwrap();
        conn.execute_batch(
            "CREATE TABLE transcript_events (session_id TEXT NOT NULL, seq INTEGER NOT NULL, event_json TEXT NOT NULL, created_at INTEGER NOT NULL, PRIMARY KEY (session_id, seq));",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO transcript_events VALUES ('sess-bare', 0, ?1, 1756548001000)",
            rusqlite::params![
                r#"{"type":"message","id":"a1","message":{"role":"assistant","model":"claude-sonnet-4-6","content":[],"usage":{"input":7,"output":3},"timestamp":1756548001000}}"#
            ],
        )
        .unwrap();
        drop(conn);
        let messages = parse_openclaw_sqlite(&bare_db);
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].provider_id, "unknown");
        assert_eq!(messages[0].model_id, "claude-sonnet-4-6");
    }

    #[test]
    fn test_parse_openclaw_sqlite_provider_and_model_fallback_order() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("openclaw-agent.sqlite");
        let conn = create_agent_db(&db_path);
        insert_session_window(
            &conn,
            "sess-a",
            Some("window-provider"),
            Some("window-model"),
            None,
        );
        insert_event(&conn, "sess-a", 0, &header_event("sess-a"), 1);
        // 1. Nothing on the message, no model event yet: the session window
        //    supplies both.
        insert_event(
            &conn,
            "sess-a",
            1,
            r#"{"type":"message","id":"a1","message":{"role":"assistant","content":[],"usage":{"input":1,"output":1},"timestamp":1756548001000}}"#,
            1_756_548_001_000,
        );
        // 2. A model_change event outranks the window.
        insert_event(
            &conn,
            "sess-a",
            2,
            r#"{"type":"model_change","id":"m1","provider":"event-provider","modelId":"event-model","timestamp":"2026-08-30T10:00:01.500Z"}"#,
            1_756_548_001_500,
        );
        insert_event(
            &conn,
            "sess-a",
            3,
            r#"{"type":"message","id":"a2","message":{"role":"assistant","content":[],"usage":{"input":1,"output":1},"timestamp":1756548002000}}"#,
            1_756_548_002_000,
        );
        // 3. The message's own fields outrank everything; empty strings do not
        //    count as present.
        insert_event(
            &conn,
            "sess-a",
            4,
            r#"{"type":"message","id":"a3","message":{"role":"assistant","provider":"message-provider","model":"message-model","content":[],"usage":{"input":1,"output":1},"timestamp":1756548003000}}"#,
            1_756_548_003_000,
        );
        insert_event(
            &conn,
            "sess-a",
            5,
            r#"{"type":"message","id":"a4","message":{"role":"assistant","provider":"","model":"","content":[],"usage":{"input":1,"output":1},"timestamp":1756548004000}}"#,
            1_756_548_004_000,
        );
        // A second session with no window row and no model anywhere: the
        // message is dropped rather than attributed to a guess, and state
        // from the first session must not leak into it.
        insert_event(
            &conn,
            "sess-b",
            0,
            r#"{"type":"message","id":"b1","message":{"role":"assistant","content":[],"usage":{"input":1,"output":1},"timestamp":1756548005000}}"#,
            1_756_548_005_000,
        );
        drop(conn);

        let messages = parse_openclaw_sqlite(&db_path);
        let by_key: Vec<(&str, &str, &str)> = messages
            .iter()
            .map(|m| {
                (
                    m.dedup_key.as_deref().unwrap(),
                    m.provider_id.as_str(),
                    m.model_id.as_str(),
                )
            })
            .collect();
        assert_eq!(
            by_key,
            vec![
                (
                    "openclaw:a1:1756548001000:1:1",
                    "window-provider",
                    "window-model"
                ),
                (
                    "openclaw:a2:1756548002000:1:1",
                    "event-provider",
                    "event-model"
                ),
                (
                    "openclaw:a3:1756548003000:1:1",
                    "message-provider",
                    "message-model"
                ),
                // Carries the last emitted message's attribution forward.
                (
                    "openclaw:a4:1756548004000:1:1",
                    "message-provider",
                    "message-model"
                ),
            ]
        );
        assert_eq!(
            messages
                .iter()
                .map(|message| message.billing_identity.clone())
                .collect::<Vec<_>>(),
            vec![
                crate::sessions::BillingIdentity::Unknown,
                crate::sessions::BillingIdentity::Known {
                    id: "event-provider".into(),
                    origin: crate::sessions::BillingIdentityOrigin::ExplicitSession,
                },
                crate::sessions::BillingIdentity::Known {
                    id: "message-provider".into(),
                    origin: crate::sessions::BillingIdentityOrigin::ExplicitRecord,
                },
                crate::sessions::BillingIdentity::Known {
                    id: "message-provider".into(),
                    origin: crate::sessions::BillingIdentityOrigin::ExplicitSession,
                },
            ]
        );
    }

    #[test]
    fn test_parse_openclaw_sqlite_counts_codex_harness_sessions() {
        // OpenClaw running Codex app-server as its agent runtime mirrors the
        // final assistant message of every turn, with the token usage Codex
        // reported (reasoning as a subset of output, cost zeroed), into its
        // own transcript. By default that Codex turn's rollout lives in a
        // per-agent CODEX_HOME nothing else scans, so this row is the only
        // local record of the usage and must be counted, not filtered on
        // `agent_harness_id`.
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("openclaw-agent.sqlite");
        let conn = create_agent_db(&db_path);
        insert_session_window(
            &conn,
            "sess-codex",
            Some("openai"),
            Some("gpt-5.2-codex"),
            Some("codex"),
        );
        insert_event(&conn, "sess-codex", 0, &header_event("sess-codex"), 1);
        insert_event(&conn, "sess-codex", 1, &user_event("u1", "hi"), 2);
        insert_event(
            &conn,
            "sess-codex",
            2,
            r#"{"type":"message","id":"c1","message":{"role":"assistant","content":[{"type":"text","text":"done"}],"api":"openai-chatgpt-responses","provider":"openai","model":"gpt-5.2-codex","usage":{"input":1200,"output":300,"cacheRead":800,"cacheWrite":0,"reasoningTokens":120,"totalTokens":2300,"cost":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0,"total":0}},"stopReason":"stop","timestamp":1756548001000}}"#,
            1_756_548_001_000,
        );
        drop(conn);

        let messages = parse_openclaw_sqlite(&db_path);
        assert_eq!(messages.len(), 1);
        let message = &messages[0];
        assert_eq!(message.client, "openclaw");
        assert_eq!(message.provider_id, "openai");
        assert_eq!(message.model_id, "gpt-5.2-codex");
        assert_eq!(message.tokens.input, 1200);
        assert_eq!(message.tokens.output, 180);
        assert_eq!(message.tokens.reasoning, 120);
        assert_eq!(message.tokens.cache_read, 800);
        // A zero provider cost is kept as zero here; the pricing pass
        // estimates it later exactly as it does for legacy JSONL rows.
        assert_eq!(message.cost, 0.0);
    }

    #[test]
    fn test_parse_openclaw_sqlite_falls_back_to_row_created_at_for_timestamp() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("openclaw-agent.sqlite");
        let conn = create_agent_db(&db_path);
        insert_session_window(
            &conn,
            "sess-a",
            Some("anthropic"),
            Some("claude-opus-4-6"),
            None,
        );
        insert_event(
            &conn,
            "sess-a",
            0,
            r#"{"type":"message","id":"a1","message":{"role":"assistant","content":[],"usage":{"input":1,"output":1}}}"#,
            1_756_548_001_000,
        );
        // Seconds-resolution `created_at` is normalized to milliseconds.
        insert_event(
            &conn,
            "sess-a",
            1,
            r#"{"type":"message","id":"a2","message":{"role":"assistant","content":[],"usage":{"input":1,"output":1}}}"#,
            1_756_548_002,
        );
        drop(conn);

        let messages = parse_openclaw_sqlite(&db_path);
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0].timestamp, 1_756_548_001_000);
        assert_eq!(messages[1].timestamp, 1_756_548_002_000);
    }

    #[test]
    fn test_parse_openclaw_sqlite_degrades_when_the_store_is_exclusively_locked() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("openclaw-agent.sqlite");
        let conn = create_agent_db(&db_path);
        insert_session_window(
            &conn,
            "sess-a",
            Some("anthropic"),
            Some("claude-opus-4-6"),
            None,
        );
        insert_event(
            &conn,
            "sess-a",
            0,
            &assistant_event(
                "a1",
                "anthropic",
                "claude-opus-4-6",
                r#"{"input":1,"output":1}"#,
                1_756_548_001_000,
            ),
            1_756_548_001_000,
        );

        // A writer that holds the store exclusively (locking_mode=EXCLUSIVE
        // plus an open write) shuts every other connection out. The parser
        // must give up on that store for this scan instead of failing it.
        conn.pragma_update(None, "locking_mode", "EXCLUSIVE")
            .unwrap();
        conn.execute_batch(
            "BEGIN IMMEDIATE;
             INSERT INTO transcript_events VALUES ('sess-a', 1, '{}', 1);",
        )
        .unwrap();
        let locked = scan_openclaw_sqlite(&db_path);
        assert!(locked.messages.is_empty());
        // Nothing was read, and the caller must not remember it as nothing
        // to read.
        assert!(!locked.complete);

        conn.execute_batch("ROLLBACK;").unwrap();
        drop(conn);
        let released = scan_openclaw_sqlite(&db_path);
        assert_eq!(released.messages.len(), 1);
        assert!(released.complete);
    }

    #[test]
    fn test_scan_openclaw_sqlite_reports_a_store_it_could_not_read_to_the_end() {
        // A read that stops partway (here the file is cut off under a table
        // that spans many pages) hands back the rows it got, marked as not
        // the whole store: worth reporting for this scan, not worth caching
        // as if it were complete.
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("openclaw-agent.sqlite");
        let conn = create_agent_db(&db_path);
        let sessions = 400;
        for index in 0..sessions {
            let session = format!("sess-{index:04}");
            insert_session_window(
                &conn,
                &session,
                Some("anthropic"),
                Some("claude-opus-4-6"),
                None,
            );
            insert_event(
                &conn,
                &session,
                0,
                &assistant_event(
                    &format!("a{index:04}"),
                    "anthropic",
                    "claude-opus-4-6",
                    r#"{"input":10,"output":5,"cacheRead":0,"cacheWrite":0}"#,
                    1_756_548_000_000 + index,
                ),
                1_756_548_000_000 + index,
            );
        }
        // Fold the WAL into the main file so cutting the file off is what
        // is read.
        conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
            .unwrap();
        drop(conn);

        let intact = scan_openclaw_sqlite(&db_path);
        assert_eq!(intact.messages.len(), sessions as usize);
        assert!(intact.complete);

        let size = std::fs::metadata(&db_path).unwrap().len();
        let file = std::fs::OpenOptions::new()
            .write(true)
            .open(&db_path)
            .unwrap();
        file.set_len(size / 3).unwrap();
        drop(file);

        // Whether SQLite fails before the first row or after some depends on
        // where the b-tree's pages ended up; either way the scan says what
        // it returned is not the store.
        let cut = scan_openclaw_sqlite(&db_path);
        assert!(!cut.complete);
        assert!(
            cut.messages.len() < sessions as usize,
            "read {} rows from a store cut to a third",
            cut.messages.len()
        );
    }

    #[test]
    fn test_scan_openclaw_sqlite_without_a_transcript_table_is_complete() {
        // Nothing to read is a complete read: there is nothing a later scan
        // would find that this one missed.
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("openclaw-agent.sqlite");
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute_batch("CREATE TABLE unrelated (id INTEGER PRIMARY KEY);")
            .unwrap();
        drop(conn);
        let scan = scan_openclaw_sqlite(&db_path);
        assert!(scan.messages.is_empty());
        assert!(scan.complete);
    }

    #[test]
    fn test_parse_openclaw_sqlite_and_jsonl_agree_on_the_same_events() {
        // The two stores share one interpretation: the same events yield the
        // same messages and the same dedup keys, which is what lets the lane
        // collapse a migrated transcript against its retained JSONL original.
        let dir = TempDir::new().unwrap();
        let events = [
            header_event("sess-a"),
            r#"{"type":"model_change","id":"m1","provider":"anthropic","modelId":"claude-opus-4-6"}"#.to_string(),
            user_event("u1", "hi"),
            assistant_event("a1", "anthropic", "claude-opus-4-6", USAGE_FULL, 1_756_548_001_000),
            r#"{"type":"message","id":"a2","message":{"role":"assistant","content":[],"usage":{"input":3,"output":4,"reasoningTokens":1},"timestamp":1756548002000}}"#.to_string(),
        ];

        let jsonl_path = dir.path().join("sess-a.jsonl");
        std::fs::write(&jsonl_path, events.join("\n")).unwrap();
        let from_jsonl = parse_openclaw_transcript(&jsonl_path);

        let db_path = dir.path().join("openclaw-agent.sqlite");
        let conn = create_agent_db(&db_path);
        insert_session_window(
            &conn,
            "sess-a",
            Some("anthropic"),
            Some("claude-opus-4-6"),
            None,
        );
        for (seq, event) in events.iter().enumerate() {
            insert_event(
                &conn,
                "sess-a",
                seq as i64,
                event,
                1_756_548_000_000 + seq as i64,
            );
        }
        drop(conn);
        let from_sqlite = parse_openclaw_sqlite(&db_path);

        assert_eq!(from_jsonl.len(), 2);
        assert_eq!(from_jsonl, from_sqlite);
        assert_eq!(
            from_jsonl[0].dedup_key.as_deref(),
            Some("openclaw:a1:1756548001000:100:30")
        );
        assert_eq!(
            from_jsonl[1].dedup_key.as_deref(),
            Some("openclaw:a2:1756548002000:3:3")
        );
        assert_eq!(from_jsonl[1].tokens.output, 3);
        assert_eq!(from_jsonl[1].tokens.reasoning, 1);
    }

    #[test]
    fn test_codex_mirror_rows_are_keyed_by_thread_and_turn_in_both_stores() {
        // The assistant row OpenClaw mirrors from a Codex app-server turn
        // carries `idempotencyKey: codex-app-server:<thread>:<turn>:assistant`.
        // Its dedup key leads with the thread and turn so the lane can replace
        // it with the rollout's record of exactly that turn, and the two
        // stores agree on the key.
        let dir = TempDir::new().unwrap();
        let mirror = r#"{"type":"message","id":"m1","message":{"role":"assistant","content":[{"type":"text","text":"done"}],"api":"openai-chatgpt-responses","provider":"openai","model":"gpt-5.2-codex","usage":{"input":400,"output":300,"cacheRead":800,"cacheWrite":0,"totalTokens":1500,"cost":{"total":0}},"idempotencyKey":"codex-app-server:0192f3a4-5b6c-7d8e-9f01-23456789abcd:turn-7:assistant","__openclaw":{"mirrorOrigin":"codex-app-server","mirrorIdentity":"turn-7:assistant"},"stopReason":"stop","timestamp":1756548001000}}"#;
        let plain = r#"{"type":"message","id":"m2","message":{"role":"assistant","content":[],"provider":"anthropic","model":"claude-opus-4-6","usage":{"input":10,"output":5},"timestamp":1756548002000}}"#;
        let events = [
            header_event("sess-a"),
            mirror.to_string(),
            plain.to_string(),
        ];

        let jsonl_path = dir.path().join("sess-a.jsonl");
        std::fs::write(&jsonl_path, events.join("\n")).unwrap();
        let from_jsonl = parse_openclaw_transcript(&jsonl_path);

        let db_path = dir.path().join("openclaw-agent.sqlite");
        let conn = create_agent_db(&db_path);
        insert_session_window(
            &conn,
            "sess-a",
            Some("openai"),
            Some("gpt-5.2-codex"),
            Some("codex"),
        );
        for (seq, event) in events.iter().enumerate() {
            insert_event(
                &conn,
                "sess-a",
                seq as i64,
                event,
                1_756_548_000_000 + seq as i64,
            );
        }
        drop(conn);
        let from_sqlite = parse_openclaw_sqlite(&db_path);

        assert_eq!(from_jsonl, from_sqlite);
        assert_eq!(from_jsonl.len(), 2);
        assert_eq!(
            from_jsonl[0].dedup_key.as_deref(),
            Some("openclaw:codex-mirror:0192f3a4-5b6c-7d8e-9f01-23456789abcd:turn-7:m1:1756548001000:400:300")
        );
        assert_eq!(
            codex_mirror_turn_from_dedup_key(from_jsonl[0].dedup_key.as_deref().unwrap()),
            Some(CodexMirrorTurn {
                thread: "0192f3a4-5b6c-7d8e-9f01-23456789abcd",
                turn: Some("turn-7"),
            })
        );
        assert_eq!(
            from_jsonl[1].dedup_key.as_deref(),
            Some("openclaw:m2:1756548002000:10:5")
        );
        assert_eq!(
            codex_mirror_turn_from_dedup_key("openclaw:m2:1756548002000:10:5"),
            None
        );

        // A mirror that names the thread but no turn keeps an empty turn
        // segment, and reads back as thread-only.
        let thread_only = mirror.replace(
            "codex-app-server:0192f3a4-5b6c-7d8e-9f01-23456789abcd:turn-7:assistant",
            "codex-app-server:0192f3a4-5b6c-7d8e-9f01-23456789abcd",
        );
        let thread_only_path = dir.path().join("sess-b.jsonl");
        std::fs::write(
            &thread_only_path,
            [header_event("sess-b"), thread_only].join("\n"),
        )
        .unwrap();
        let from_thread_only = parse_openclaw_transcript(&thread_only_path);
        assert_eq!(
            from_thread_only[0].dedup_key.as_deref(),
            Some("openclaw:codex-mirror:0192f3a4-5b6c-7d8e-9f01-23456789abcd::m1:1756548001000:400:300")
        );
        assert_eq!(
            codex_mirror_turn_from_dedup_key(from_thread_only[0].dedup_key.as_deref().unwrap()),
            Some(CodexMirrorTurn {
                thread: "0192f3a4-5b6c-7d8e-9f01-23456789abcd",
                turn: None,
            })
        );
    }

    #[test]
    fn test_fork_copies_share_a_dedup_key_across_sessions() {
        // `/fork` copies the visible path of a transcript into a new session
        // with the same ids, timestamps and usage. Those tokens were spent
        // once, so both copies must key the same; a different event that
        // merely reuses an id (a later timestamp) must not.
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("openclaw-agent.sqlite");
        let conn = create_agent_db(&db_path);
        insert_session_window(
            &conn,
            "sess-a",
            Some("anthropic"),
            Some("claude-opus-4-6"),
            None,
        );
        insert_session_window(
            &conn,
            "sess-fork",
            Some("anthropic"),
            Some("claude-opus-4-6"),
            None,
        );
        let original = assistant_event(
            "a1",
            "anthropic",
            "claude-opus-4-6",
            r#"{"input":100,"output":50}"#,
            1_756_548_001_000,
        );
        insert_event(&conn, "sess-a", 0, &original, 1_756_548_001_000);
        insert_event(&conn, "sess-fork", 0, &original, 1_756_548_900_000);
        insert_event(
            &conn,
            "sess-fork",
            1,
            &assistant_event(
                "a1",
                "anthropic",
                "claude-opus-4-6",
                r#"{"input":100,"output":50}"#,
                1_756_548_950_000,
            ),
            1_756_548_950_000,
        );
        // A timestamp-less event is keyed by its id and usage alone: the
        // fork copy carries the same id and usage, and the timestamp a store
        // fills in (the row's `created_at` here) differs per copy, so it must
        // not take part — and neither may the session, or the copy would
        // count again.
        let timeless = r#"{"type":"message","id":"t1","message":{"role":"assistant","provider":"anthropic","model":"claude-opus-4-6","content":[],"usage":{"input":1,"output":1}}}"#;
        insert_event(&conn, "sess-a", 1, timeless, 1_756_548_002_000);
        insert_event(&conn, "sess-fork", 2, timeless, 1_756_548_960_000);
        drop(conn);

        let messages = parse_openclaw_sqlite(&db_path);
        let keys: Vec<(&str, &str)> = messages
            .iter()
            .map(|m| (m.session_id.as_str(), m.dedup_key.as_deref().unwrap()))
            .collect();
        assert_eq!(
            keys,
            vec![
                ("sess-a", "openclaw:a1:1756548001000:100:50"),
                ("sess-a", "openclaw:t1:1:1"),
                ("sess-fork", "openclaw:a1:1756548001000:100:50"),
                ("sess-fork", "openclaw:a1:1756548950000:100:50"),
                ("sess-fork", "openclaw:t1:1:1"),
            ]
        );
        // The store's own timestamp still reaches the message.
        assert_eq!(messages[1].timestamp, 1_756_548_002_000);
        assert_eq!(messages[4].timestamp, 1_756_548_960_000);
    }

    #[test]
    fn test_transcript_bookkeeping_assistant_rows_are_ignored() {
        // OpenClaw writes its own assistant rows for channel delivery mirrors
        // and gateway-injected notices (`api: "openclaw-transcript"`,
        // provider `openclaw`, model `delivery-mirror` / `gateway-injected`,
        // zero usage). They are not model output and must not count, not
        // even as messages.
        let dir = TempDir::new().unwrap();
        let content = r#"{"type":"message","id":"d1","message":{"role":"assistant","api":"openclaw-transcript","provider":"openclaw","model":"delivery-mirror","content":[{"type":"text","text":"delivered"}],"usage":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0,"totalTokens":0,"cost":{"total":0}},"timestamp":1756548001000}}
{"type":"message","id":"g1","message":{"role":"assistant","provider":"openclaw","model":"gateway-injected","content":[],"usage":{"input":0,"output":0},"timestamp":1756548002000}}
{"type":"message","id":"a1","message":{"role":"assistant","provider":"anthropic","model":"claude-opus-4-6","content":[],"usage":{"input":10,"output":5},"timestamp":1756548003000}}"#;
        let session_path = create_test_session(&dir, "session.jsonl", content);
        let messages = parse_openclaw_session(Path::new(&session_path), "test-session");
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].model_id, "claude-opus-4-6");

        let db_path = dir.path().join("openclaw-agent.sqlite");
        let conn = create_agent_db(&db_path);
        insert_session_window(
            &conn,
            "sess-a",
            Some("anthropic"),
            Some("claude-opus-4-6"),
            None,
        );
        for (seq, line) in content.lines().enumerate() {
            insert_event(
                &conn,
                "sess-a",
                seq as i64,
                line,
                1_756_548_000_000 + seq as i64,
            );
        }
        drop(conn);
        let from_sqlite = parse_openclaw_sqlite(&db_path);
        assert_eq!(from_sqlite.len(), 1);
        assert_eq!(from_sqlite[0].model_id, "claude-opus-4-6");
    }

    #[test]
    fn test_classify_openclaw_jsonl_paths() {
        use OpenClawJsonlKind::*;
        let root = Path::new("/home/u/.openclaw/agents");
        assert_eq!(
            classify_openclaw_jsonl(&root.join("main/sessions/abc.jsonl")),
            Transcript
        );
        assert_eq!(
            classify_openclaw_jsonl(
                &root.join("main/sessions/abc.jsonl.reset.2026-08-30T10-00-00.000Z")
            ),
            Transcript
        );
        assert_eq!(
            classify_openclaw_jsonl(
                &root.join("main/agent/codex-home/sessions/2026/08/30/rollout-2026-08-30T10-00-00-0192f3a4-5b6c-7d8e-9f01-23456789abcd.jsonl")
            ),
            CodexRollout
        );
        assert_eq!(
            classify_openclaw_jsonl(
                &root.join("main/agent/codex-home/archived_sessions/rollout-x.jsonl")
            ),
            CodexRollout
        );
        for session_root in ["sessions", "archived_sessions"] {
            assert_eq!(
                classify_openclaw_jsonl(&root.join(format!(
                    "main/agent/cli-auth/codex/default/{session_root}/2026/08/30/rollout-2026-08-30T10-00-00-0192f3a4-5b6c-7d8e-9f01-23456789abcd.jsonl"
                ))),
                CodexRollout,
                "legacy cli-auth Codex {session_root} must be OpenClaw-owned"
            );
        }
        assert_eq!(
            classify_openclaw_jsonl(&root.join("main/agent/codex-home/history.jsonl")),
            CodexHomeOther
        );
        assert_eq!(
            classify_openclaw_jsonl(&root.join("main/agent/cli-auth/codex/default/history.jsonl")),
            CodexHomeOther
        );
        // A session that happens to be named like the directory is still a transcript.
        assert_eq!(
            classify_openclaw_jsonl(&root.join("main/sessions/codex-home/sessions/x.jsonl")),
            Transcript
        );
        assert_eq!(
            classify_openclaw_jsonl(
                &root.join("main/agent/cli-auth/other/default/sessions/x.jsonl")
            ),
            Transcript
        );
    }

    #[test]
    fn test_parse_openclaw_session_dedup_key_requires_an_event_id() {
        let dir = TempDir::new().unwrap();
        let content = r#"{"type":"model_change","provider":"anthropic","modelId":"claude-opus-4-6"}
{"type":"message","message":{"role":"assistant","content":[],"usage":{"input":10,"output":5},"timestamp":1700000000000}}
{"type":"message","id":"","message":{"role":"assistant","content":[],"usage":{"input":10,"output":5},"timestamp":1700000001000}}
{"type":"message","id":"abc12345","message":{"role":"assistant","content":[],"usage":{"input":10,"output":5},"timestamp":1700000002000}}"#;

        let session_path = create_test_session(&dir, "session.jsonl", content);
        let messages = parse_openclaw_session(Path::new(&session_path), "test-session");

        assert_eq!(messages.len(), 3);
        assert_eq!(messages[0].dedup_key, None);
        assert_eq!(messages[1].dedup_key, None);
        assert_eq!(
            messages[2].dedup_key.as_deref(),
            Some("openclaw:abc12345:1700000002000:10:5")
        );
    }

    #[test]
    fn test_parse_openclaw_session_reasoning_tokens_never_exceed_output() {
        let dir = TempDir::new().unwrap();
        let content = r#"{"type":"message","id":"a1","message":{"role":"assistant","provider":"openai","model":"gpt-5.2","content":[],"usage":{"input":10,"output":5,"reasoningTokens":9},"timestamp":1700000000000}}"#;

        let session_path = create_test_session(&dir, "session.jsonl", content);
        let messages = parse_openclaw_session(Path::new(&session_path), "test-session");

        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].tokens.output, 0);
        assert_eq!(messages[0].tokens.reasoning, 5);
    }
}

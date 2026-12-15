use crate::process_liveness::pid_is_alive;
use anyhow::{Context, Result};
use fs2::FileExt;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const DEFAULT_MAX_RPC_BODY_BYTES: usize = 128 * 1024 * 1024;
const MAX_IDENTITY_PROBE_BYTES: usize = 4096;
const ANTIGRAVITY_MANIFEST_VERSION: i32 = 1;

pub fn max_rpc_body_bytes() -> usize {
    std::env::var("TOKSCALE_ANTIGRAVITY_MAX_RPC_BODY_BYTES")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .filter(|&v| v > 0 && v < usize::MAX)
        .unwrap_or(DEFAULT_MAX_RPC_BODY_BYTES)
}

/// Wall clock one `sync` may waste on failed trajectory-enrichment RPCs before
/// it stops attempting them at all. See [`TrajectoryEnrichmentBudget`].
const TRAJECTORY_ENRICHMENT_BUDGET: Duration = Duration::from_secs(60);

/// Consecutive enrichment failures on one connection before that connection is
/// written off for the rest of the sync. See [`TrajectoryEnrichmentBudget`].
const TRAJECTORY_ENRICHMENT_FAILURE_THRESHOLD: u32 = 2;

/// Routine submit must not wait on a sick local language server once per
/// retained session. This deadline applies to list, metadata and trajectory
/// RPCs together; explicit `antigravity sync` remains manually controlled.
const IMPLICIT_SYNC_DEADLINE: Duration = Duration::from_secs(60);
const DEFAULT_RPC_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, Copy)]
struct SyncDeadline {
    expires_at: Instant,
    /// Clock this deadline is measured against, always [`Instant::now`] in
    /// production. Tests substitute a clock they step by hand so that "the
    /// budget ran out during RPC X" is an ordering fact rather than a race
    /// between the runner and the wall clock.
    now: fn() -> Instant,
}

impl SyncDeadline {
    fn new(budget: Duration) -> Self {
        Self::with_clock(budget, Instant::now)
    }

    fn with_clock(budget: Duration, now: fn() -> Instant) -> Self {
        Self {
            expires_at: now() + budget,
            now,
        }
    }

    fn remaining_timeout(&self) -> Result<Duration> {
        let remaining = self.expires_at.saturating_duration_since((self.now)());
        if remaining.is_zero() {
            anyhow::bail!("Antigravity implicit sync deadline expired")
        }
        Ok(remaining.min(DEFAULT_RPC_TIMEOUT))
    }
}

#[cfg(not(target_os = "windows"))]
static HTTPS_RPC_RUNTIME: OnceLock<tokio::runtime::Runtime> = OnceLock::new();

#[cfg(not(target_os = "windows"))]
static HTTPS_RPC_CLIENT: OnceLock<reqwest::Client> = OnceLock::new();

static RPC_TRANSPORT: OnceLock<Mutex<HashMap<u16, (u32, RpcTransport)>>> = OnceLock::new();

/// Which transport an Antigravity RPC port has already answered on.
///
/// `rpc_request` tries plaintext first and falls back to TLS. A DesktopAgent
/// that only speaks TLS therefore pays the doomed plaintext leg — and its full
/// 10s read timeout, since a TLS listener given plaintext may simply wait for a
/// ClientHello that never comes — on *every* RPC. `sync` issues one RPC per
/// session (`try_fetch_session_artifact`), so that cost is multiplied by the
/// user's whole history. `probe_heartbeat` already learns the answer during
/// discovery; this is where that answer is kept instead of thrown away.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RpcTransport {
    PlainHttp,
    Https,
}

fn rpc_transport_cache() -> &'static Mutex<HashMap<u16, (u32, RpcTransport)>> {
    RPC_TRANSPORT.get_or_init(|| Mutex::new(HashMap::new()))
}

/// A poisoned lock only means some other thread panicked mid-update; the cache
/// is an optimization, so treat that as "unknown" rather than propagating.
pub(crate) fn cached_rpc_transport(pid: u32, port: u16) -> Option<RpcTransport> {
    let (cached_pid, transport) = rpc_transport_cache().lock().ok()?.get(&port).copied()?;
    (cached_pid == pid).then_some(transport)
}

pub(crate) fn remember_rpc_transport(pid: u32, port: u16, transport: RpcTransport) {
    if let Ok(mut cache) = rpc_transport_cache().lock() {
        cache.insert(port, (pid, transport));
    }
}

fn home_dir() -> Result<PathBuf> {
    crate::paths::home_dir().context("Could not determine home directory")
}

/// Conversation databases current Antigravity desktop, IDE extension, and CLI
/// builds write under `<gemini home>/<app data dir>/conversations/`.
///
/// The scanner reads these SQLite files directly, so they need neither a
/// running language server nor the RPC sync cache. `status` counts them only
/// to explain where Antigravity usage already comes from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct LocalConversationDir {
    path: PathBuf,
    count: usize,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct LocalConversationDatabases {
    dirs: Vec<LocalConversationDir>,
}

impl LocalConversationDatabases {
    fn total(&self) -> usize {
        self.dirs.iter().map(|dir| dir.count).sum()
    }
}

fn local_conversation_databases() -> LocalConversationDatabases {
    match home_dir() {
        Ok(home) => local_conversation_databases_in(&home, true),
        Err(_) => LocalConversationDatabases::default(),
    }
}

fn local_conversation_databases_in(home: &Path, use_env_roots: bool) -> LocalConversationDatabases {
    // Report exactly the roots the scanner scans for the two Antigravity
    // conversation-database clients: the registered client roots (which honor
    // `GEMINI_CLI_HOME`/`T3CODE_HOME` the same way scans do) plus the scanner's
    // built-in extra roots (default Insiders, env Gemini homes, T3 provider
    // homes, and Orca session dirs). Deriving the list from the scanner keeps
    // `status` from describing directories nothing reads.
    let home_str = home.to_string_lossy().to_string();
    let mut roots: Vec<PathBuf> = [
        tokscale_core::ClientId::AntigravityCli,
        tokscale_core::ClientId::AntigravityExtension,
    ]
    .into_iter()
    .map(|client| {
        PathBuf::from(
            client
                .data()
                .resolve_path_with_env_strategy(&home_str, use_env_roots),
        )
    })
    .collect();
    let enabled = std::collections::HashSet::from([
        tokscale_core::ClientId::AntigravityCli,
        tokscale_core::ClientId::AntigravityExtension,
    ]);
    roots.extend(
        tokscale_core::scanner::built_in_extra_scan_paths_for(&home_str, &enabled, use_env_roots)
            .into_iter()
            .map(|(_, path)| path),
    );

    let mut seen_roots = std::collections::HashSet::new();
    let mut seen_files = std::collections::HashSet::new();
    let mut dirs = Vec::new();
    for root in roots {
        if !root.is_dir() {
            continue;
        }
        let canonical_root = fs::canonicalize(&root).unwrap_or_else(|_| root.clone());
        if !seen_roots.insert(canonical_root) {
            continue;
        }
        let mut count = 0usize;
        // Same file filter the scanner applies, so `-wal`/`-shm` sidecars and
        // older builds' encrypted `.pb` conversations are not counted. A file
        // reachable through several roots is counted once; the first root in
        // scanner order keeps it.
        for path in tokscale_core::scanner::scan_directory(&root.to_string_lossy(), "*.db") {
            let key = fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
            if seen_files.insert(key) {
                count += 1;
            }
        }
        if count > 0 {
            dirs.push(LocalConversationDir { path: root, count });
        }
    }
    // Presentation order is path-stable; the scanner order above only decides
    // which root a shared file is attributed to.
    dirs.sort_by(|left, right| left.path.cmp(&right.path));
    LocalConversationDatabases { dirs }
}

fn antigravity_status_hint(
    local_conversation_databases: usize,
    cached_sessions: usize,
    detected_connections: usize,
) -> &'static str {
    if local_conversation_databases > 0 && detected_connections == 0 {
        "Local conversation databases are scanned automatically; no RPC sync is needed for them."
    } else if local_conversation_databases == 0 && cached_sessions == 0 && detected_connections == 0
    {
        "No local conversation databases or cached sessions found; start Antigravity before running `tokscale antigravity sync`."
    } else {
        "Run `tokscale antigravity sync` to refresh the local cache before reporting."
    }
}

fn antigravity_data_roots() -> Result<Vec<PathBuf>> {
    let gemini_dir = home_dir()?.join(".gemini");
    let mut roots = Vec::new();
    for name in [
        "antigravity-ide",
        "antigravity",
        "antigravity-backup",
        "antigravity-insiders",
    ] {
        let root = gemini_dir.join(name);
        if !roots.contains(&root) {
            roots.push(root);
        }
    }
    Ok(roots)
}

pub fn get_antigravity_cache_dir() -> Result<PathBuf> {
    // Route through `paths::get_config_dir()` so `TOKSCALE_CONFIG_DIR`
    // covers the antigravity sync cache too — without this, an isolated
    // CI profile would still leak to the host's
    // `~/.config/tokscale/antigravity-cache/`. On macOS and Linux without
    // an override the resolved path is byte-identical to the historic
    // hardcoded `~/.config/tokscale/antigravity-cache/`, so existing
    // users see no path change and no data migration is required.
    Ok(crate::paths::get_config_dir().join("antigravity-cache"))
}

pub fn get_antigravity_sessions_dir() -> Result<PathBuf> {
    Ok(get_antigravity_cache_dir()?.join("sessions"))
}

pub fn get_antigravity_manifest_path() -> Result<PathBuf> {
    Ok(get_antigravity_cache_dir()?.join("manifest.json"))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AntigravityManifest {
    pub version: i32,
    #[serde(rename = "syncedAt")]
    pub synced_at: Option<String>,
    pub connections: Vec<ManifestConnectionEntry>,
    pub sessions: Vec<ManifestSessionEntry>,
}

#[derive(Debug, Clone)]
pub struct AntigravityConnection {
    pub pid: u32,
    pub port: u16,
    pub csrf_token: String,
    pub fingerprint: String,
}

#[derive(Debug, Clone)]
struct ProcessCandidate {
    pid: u32,
    ppid: u32,
    declared_port: Option<u16>,
    csrf_token: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TrajectorySummary {
    #[serde(rename = "sessionId")]
    pub session_id: String,
    #[serde(rename = "lastModifiedMs")]
    pub last_modified_ms: Option<i64>,
    #[serde(rename = "stepCount")]
    pub step_count: Option<i32>,
    #[serde(rename = "connectionFingerprint")]
    pub connection_fingerprint: String,
}

impl Default for AntigravityManifest {
    fn default() -> Self {
        Self {
            version: ANTIGRAVITY_MANIFEST_VERSION,
            synced_at: None,
            connections: Vec::new(),
            sessions: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ManifestConnectionEntry {
    pub fingerprint: String,
    pub pid: u32,
    pub port: u16,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ManifestSessionEntry {
    #[serde(rename = "sessionId")]
    pub session_id: String,
    #[serde(rename = "artifactPath")]
    pub artifact_path: String,
    #[serde(rename = "lastModifiedMs")]
    pub last_modified_ms: Option<i64>,
    #[serde(rename = "stepCount")]
    pub step_count: Option<i32>,
    #[serde(rename = "connectionFingerprint")]
    pub connection_fingerprint: String,
    #[serde(rename = "artifactHash")]
    pub artifact_hash: Option<String>,
}

#[derive(Debug, Serialize)]
struct AntigravityStatus {
    #[serde(rename = "cacheDir")]
    cache_dir: String,
    #[serde(rename = "manifestPath")]
    manifest_path: String,
    #[serde(rename = "cacheExists")]
    cache_exists: bool,
    #[serde(rename = "sessionsDirExists")]
    sessions_dir_exists: bool,
    #[serde(rename = "manifestExists")]
    manifest_exists: bool,
    #[serde(rename = "detectedConnections")]
    detected_connections: usize,
    #[serde(rename = "localConversationDatabases")]
    local_conversation_databases: usize,
    #[serde(rename = "localConversationDirs")]
    local_conversation_dirs: Vec<LocalConversationDir>,
    #[serde(rename = "cachedSessions")]
    cached_sessions: usize,
    #[serde(rename = "lastSyncedAt")]
    last_synced_at: Option<String>,
}

#[derive(Debug, Clone)]
struct SessionArtifact {
    contents: String,
    last_modified_ms: Option<i64>,
    step_count: Option<i32>,
    artifact_hash: Option<String>,
}

#[derive(Debug, Clone)]
struct SessionCandidate {
    session_id: String,
    last_modified_ms: Option<i64>,
    artifact_path: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct SyncAntigravityResult {
    /// All discovered work completed without a recoverable RPC failure.
    pub synced: bool,
    /// Some fresh artifacts were persisted, but another RPC failed. The scanner
    /// can safely use the fresh and retained artifacts, but submit must warn.
    pub partial: bool,
    /// Artifacts fetched from a live language server in this run.
    pub sessions: usize,
    /// Older artifacts retained after a recoverable failure.
    pub retained_sessions: usize,
    /// Sessions or connection lists that could not be refreshed in this run.
    pub failed_sessions: usize,
    pub connections: usize,
    pub error: Option<String>,
}

#[derive(Debug, Default)]
struct SyncCacheOutcome {
    synced_sessions: usize,
    retained_sessions: usize,
    failed_sessions: usize,
    partial_error: Option<anyhow::Error>,
}

pub fn has_antigravity_cache() -> bool {
    let sessions_dir = match get_antigravity_sessions_dir() {
        Ok(dir) => dir,
        Err(_) => return false,
    };
    if !sessions_dir.exists() {
        return false;
    }
    match fs::read_dir(sessions_dir) {
        Ok(mut entries) => entries.next().is_some(),
        Err(_) => false,
    }
}

pub fn sync_antigravity_cache_with_connections(
    connections: &[AntigravityConnection],
    explicit: bool,
) -> SyncAntigravityResult {
    if connections.is_empty() {
        return SyncAntigravityResult {
            synced: false,
            partial: false,
            sessions: 0,
            retained_sessions: 0,
            failed_sessions: 0,
            connections: 0,
            error: None,
        };
    }
    match sync_antigravity_cache_impl(connections, explicit) {
        Ok(outcome) => {
            let partial = outcome.partial_error.is_some();
            SyncAntigravityResult {
                synced: !partial,
                partial,
                sessions: outcome.synced_sessions,
                retained_sessions: outcome.retained_sessions,
                failed_sessions: outcome.failed_sessions,
                connections: connections.len(),
                error: outcome.partial_error.map(|err| err.to_string()),
            }
        }
        Err(err) => SyncAntigravityResult {
            synced: false,
            partial: false,
            sessions: 0,
            retained_sessions: 0,
            failed_sessions: 0,
            connections: connections.len(),
            error: Some(err.to_string()),
        },
    }
}

pub fn sync_antigravity_cache(explicit: bool) -> SyncAntigravityResult {
    let connections = match detect_antigravity_connections() {
        Ok(conns) => conns,
        Err(err) => {
            return SyncAntigravityResult {
                synced: false,
                partial: false,
                sessions: 0,
                retained_sessions: 0,
                failed_sessions: 0,
                connections: 0,
                error: Some(err.to_string()),
            };
        }
    };
    sync_antigravity_cache_with_connections(&connections, explicit)
}

fn sync_antigravity_cache_impl(
    connections: &[AntigravityConnection],
    explicit: bool,
) -> Result<SyncCacheOutcome> {
    let deadline = (!explicit).then(|| SyncDeadline::new(IMPLICIT_SYNC_DEADLINE));
    sync_antigravity_cache_impl_with_deadline(connections, explicit, deadline)
}

fn sync_antigravity_cache_impl_with_deadline(
    connections: &[AntigravityConnection],
    explicit: bool,
    deadline: Option<SyncDeadline>,
) -> Result<SyncCacheOutcome> {
    use colored::Colorize;

    let cache_dir = get_antigravity_cache_dir()?;
    let sessions_dir = get_antigravity_sessions_dir()?;
    ensure_config_dir()?;
    ensure_dir(&cache_dir)?;
    ensure_dir(&sessions_dir)?;

    let _lock = SyncLockGuard::acquire(&cache_dir)?;

    let manifest = load_antigravity_manifest()?;
    let mut outcome = SyncCacheOutcome::default();
    let (summaries, list_errors) =
        list_trajectory_summaries_with_errors(connections, deadline.as_ref());
    outcome.failed_sessions += list_errors.len();
    if let Some(err) = list_errors.into_iter().next() {
        outcome.partial_error = Some(err);
    }
    let filesystem_candidates = scan_filesystem_session_candidates()?;
    let export_candidates = merge_export_candidates(&manifest, &summaries, &filesystem_candidates);
    let mut next_manifest = AntigravityManifest {
        version: ANTIGRAVITY_MANIFEST_VERSION,
        synced_at: Some(chrono::Utc::now().to_rfc3339()),
        connections: connections
            .iter()
            .map(|connection| ManifestConnectionEntry {
                fingerprint: connection.fingerprint.clone(),
                pid: connection.pid,
                port: connection.port,
            })
            .collect(),
        sessions: Vec::new(),
    };

    // One budget for the whole sync: the enrichment RPCs it bounds all run
    // under the exclusive cache lock acquired above.
    let mut enrichment = TrajectoryEnrichmentBudget::new();

    for candidate in &export_candidates {
        if let Some(summary) = find_summary_for_candidate(&summaries, &candidate.session_id) {
            match fetch_session_artifact(summary, connections, &mut enrichment, deadline.as_ref()) {
                Ok(Some(artifact)) => {
                    let path = write_session_artifact(&summary.session_id, &artifact.contents)?;
                    let relative_path = to_relative_artifact_path(&path)?;

                    next_manifest.sessions.push(ManifestSessionEntry {
                        session_id: summary.session_id.clone(),
                        artifact_path: relative_path,
                        last_modified_ms: artifact.last_modified_ms,
                        step_count: artifact.step_count,
                        connection_fingerprint: summary.connection_fingerprint.clone(),
                        artifact_hash: artifact.artifact_hash,
                    });
                    outcome.synced_sessions += 1;
                    continue;
                }
                Ok(None) => {
                    if let Some(previous) = manifest
                        .sessions
                        .iter()
                        .find(|entry| entry.session_id == candidate.session_id)
                    {
                        next_manifest.sessions.push(previous.clone());
                        outcome.retained_sessions += 1;
                        continue;
                    } else if let Some(preserved) = cached_manifest_session_entry(
                        &candidate.session_id,
                        candidate.last_modified_ms,
                        &summary.connection_fingerprint,
                    ) {
                        next_manifest.sessions.push(preserved);
                        outcome.retained_sessions += 1;
                        continue;
                    }
                    continue;
                }
                Err(err) => {
                    outcome.failed_sessions += 1;
                    if outcome.partial_error.is_none() {
                        outcome.partial_error = Some(err);
                    }
                    if let Some(previous) = manifest
                        .sessions
                        .iter()
                        .find(|entry| entry.session_id == candidate.session_id)
                    {
                        next_manifest.sessions.push(previous.clone());
                        outcome.retained_sessions += 1;
                        continue;
                    } else if let Some(preserved) = cached_manifest_session_entry(
                        &candidate.session_id,
                        candidate.last_modified_ms,
                        &summary.connection_fingerprint,
                    ) {
                        next_manifest.sessions.push(preserved);
                        outcome.retained_sessions += 1;
                        continue;
                    }
                    continue;
                }
            }
        }

        match fetch_historical_session_artifact(
            &candidate.session_id,
            connections,
            candidate,
            &mut enrichment,
            deadline.as_ref(),
        ) {
            Ok(Some(entry)) => {
                next_manifest.sessions.push(entry);
                outcome.synced_sessions += 1;
                continue;
            }
            Ok(None) => {}
            Err(err) => {
                outcome.failed_sessions += 1;
                if outcome.partial_error.is_none() {
                    outcome.partial_error = Some(err);
                }
            }
        }

        if let Some(previous) = manifest
            .sessions
            .iter()
            .find(|entry| entry.session_id == candidate.session_id)
        {
            next_manifest.sessions.push(previous.clone());
            outcome.retained_sessions += 1;
        } else if let Some(preserved) = cached_manifest_session_entry(
            &candidate.session_id,
            candidate.last_modified_ms,
            connections
                .first()
                .map(|c| c.fingerprint.as_str())
                .unwrap_or_default(),
        ) {
            next_manifest.sessions.push(preserved);
            outcome.retained_sessions += 1;
        }
    }

    next_manifest
        .sessions
        .sort_by(|left, right| left.session_id.cmp(&right.session_id));
    next_manifest
        .sessions
        .dedup_by(|left, right| left.session_id == right.session_id);
    save_antigravity_manifest(&next_manifest)?;
    cleanup_stale_session_artifacts(&manifest, &next_manifest)?;

    let count = next_manifest.sessions.len();

    if explicit && outcome.partial_error.is_none() {
        println!("\n  {}", "Antigravity sync".cyan());
        println!(
            "  {}",
            "Synced local Antigravity cache from running language servers.".bright_black()
        );
        println!(
            "  {}",
            format!("cache: {}", cache_dir.display()).bright_black()
        );
        println!(
            "  {}",
            format!("known sessions: {}", manifest.sessions.len()).bright_black()
        );
        println!(
            "  {}",
            format!("detected connections: {}", connections.len()).bright_black()
        );
        println!(
            "  {}",
            format!("detected sessions: {}", summaries.len()).bright_black()
        );
        println!(
            "  {}",
            format!("filesystem candidates: {}", filesystem_candidates.len()).bright_black()
        );
        println!(
            "  {}",
            format!("export candidates: {}", export_candidates.len()).bright_black()
        );
        println!(
            "  {}",
            format!("cached sessions after sync: {}", count).bright_black()
        );
        println!();
    }

    Ok(outcome)
}

pub fn run_antigravity_sync() -> Result<()> {
    let result = sync_antigravity_cache(true);
    if let Some(err) = result.error {
        anyhow::bail!("{err}");
    }
    if result.connections == 0 {
        println!(
            "No Antigravity language-server connections detected. Desktop usage was not synced."
        );
        println!("Run `tokscale antigravity status` to check cached usage and local databases.");
    }
    Ok(())
}

pub fn run_antigravity_status(json: bool) -> Result<()> {
    use colored::Colorize;

    let cache_dir = get_antigravity_cache_dir()?;
    let sessions_dir = get_antigravity_sessions_dir()?;
    let manifest_path = get_antigravity_manifest_path()?;
    let connections = detect_antigravity_connections()?;
    let local = local_conversation_databases();
    let manifest = load_antigravity_manifest()?;

    let status = AntigravityStatus {
        cache_dir: cache_dir.display().to_string(),
        manifest_path: manifest_path.display().to_string(),
        cache_exists: cache_dir.exists(),
        sessions_dir_exists: sessions_dir.exists(),
        manifest_exists: manifest_path.exists(),
        detected_connections: connections.len(),
        local_conversation_databases: local.total(),
        local_conversation_dirs: local.dirs,
        cached_sessions: manifest.sessions.len(),
        last_synced_at: manifest.synced_at,
    };

    if json {
        println!("{}", serde_json::to_string_pretty(&status)?);
        return Ok(());
    }

    println!("\n  {}", "Antigravity status".cyan());
    println!(
        "  {}",
        format!("cache dir: {}", status.cache_dir).bright_black()
    );
    println!(
        "  {}",
        format!("sessions dir: {}", bool_label(status.sessions_dir_exists)).bright_black()
    );
    println!(
        "  {}",
        format!("manifest: {}", bool_label(status.manifest_exists)).bright_black()
    );
    println!(
        "  {}",
        format!("detected connections: {}", status.detected_connections).bright_black()
    );
    println!(
        "  {}",
        format!("cached sessions: {}", status.cached_sessions).bright_black()
    );
    if let Some(last_synced_at) = &status.last_synced_at {
        println!(
            "  {}",
            format!("last synced: {}", last_synced_at).bright_black()
        );
    }
    println!(
        "  {}",
        format!(
            "local conversation databases: {}",
            status.local_conversation_databases
        )
        .bright_black()
    );
    for dir in &status.local_conversation_dirs {
        println!(
            "    {}",
            format!("{}: {}", dir.path.display(), dir.count).bright_black()
        );
    }
    println!(
        "  {}",
        antigravity_status_hint(
            status.local_conversation_databases,
            status.cached_sessions,
            status.detected_connections,
        )
        .bright_black()
    );
    println!();
    Ok(())
}

pub fn run_antigravity_purge_cache() -> Result<()> {
    use colored::Colorize;

    let cache_dir = get_antigravity_cache_dir()?;
    let cache_lock = CacheOperationLockGuard::acquire(&cache_dir, "Antigravity cache operation")?;
    if cache_dir.exists() {
        // Hold the same legacy-visible lock as sync while purging. An old
        // binary does not know the parent lock, so a pre-delete PID check
        // alone leaves a TOCTOU window for it to create `sync.lock`.
        let _sync_lock = SyncLockGuard::acquire_with_cache_lock(&cache_dir, cache_lock)?;
        for entry in fs::read_dir(&cache_dir)? {
            let entry = entry?;
            if entry.file_name() == "sync.lock" {
                continue;
            }
            let path = entry.path();
            if path.is_dir() {
                fs::remove_dir_all(path)?;
            } else {
                fs::remove_file(path)?;
            }
        }
        println!(
            "\n  {}\n",
            format!("✓ Deleted {}", cache_dir.display()).green()
        );
    } else {
        println!("\n  {}\n", "No Antigravity cache to delete.".bright_black());
    }
    Ok(())
}

fn ensure_dir(path: &Path) -> Result<()> {
    if !path.exists() {
        fs::create_dir_all(path)?;
    }
    Ok(())
}

fn ensure_config_dir() -> Result<()> {
    let config_dir = crate::paths::get_config_dir();
    if !config_dir.exists() {
        fs::create_dir_all(&config_dir)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&config_dir, fs::Permissions::from_mode(0o700))?;
        }
    }
    Ok(())
}

#[derive(Debug)]
struct SyncLockGuard {
    _cache_lock: CacheOperationLockGuard,
    _os_file: std::fs::File,
    path: PathBuf,
    record: String,
}

/// Serializes operations that create or remove the cache directory itself.
///
/// `sync.lock` lives inside that directory, so it cannot protect its own
/// inode from `purge-cache`: removing the directory unlinks a held lock while
/// a later sync creates and locks a replacement. Keep this lock beside the
/// cache instead, where purge never removes it.
#[derive(Debug)]
struct CacheOperationLockGuard {
    _file: std::fs::File,
}

impl CacheOperationLockGuard {
    fn acquire(cache_dir: &Path, operation: &str) -> Result<Self> {
        let lock_path = cache_dir.with_extension("lock");
        if let Some(parent) = lock_path.parent() {
            std::fs::create_dir_all(parent).with_context(|| {
                format!(
                    "Failed to create Antigravity lock directory at {}",
                    parent.display()
                )
            })?;
        }

        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)
            .with_context(|| {
                format!(
                    "Failed to open Antigravity cache operation lock at {}",
                    lock_path.display()
                )
            })?;

        match file.try_lock_exclusive() {
            Ok(()) => Ok(Self { _file: file }),
            Err(err) if crate::commands::autosubmit::is_lock_contention(&err) => {
                anyhow::bail!("Another tokscale {operation} is in progress; aborting")
            }
            Err(err) => Err(anyhow::Error::new(err)
                .context("Failed to acquire Antigravity cache operation lock")),
        }
    }
}

impl SyncLockGuard {
    /// Take exclusive ownership of the Antigravity sync for as long as the
    /// returned guard lives.
    ///
    /// Ownership is the kernel's exclusive lock on the file, not the bytes
    /// inside it. The previous protocol created the lock file, then wrote its
    /// pid, then probed that pid's liveness to decide whether to unlink and
    /// retry — a read-decide-unlink sequence that is not atomic. Two
    /// contenders could find the same dead owner and both proceed, a
    /// contender arriving before the pid was written read an empty file and
    /// evicted a live owner, and a recycled pid could make a stranger look
    /// like the owner. The companion OS lock prevents those races between new
    /// binaries, while the visible PID record remains readable by older
    /// binaries during a rolling upgrade.
    ///
    /// On normal release the guard removes only its own visible record while
    /// holding the companion lock. After a crash, a surviving visible record
    /// fails closed and requires the documented user-mediated recovery.
    fn acquire(cache_dir: &Path) -> Result<Self> {
        let cache_lock = CacheOperationLockGuard::acquire(cache_dir, "antigravity sync")?;
        Self::acquire_with_cache_lock(cache_dir, cache_lock)
    }

    fn acquire_with_cache_lock(
        cache_dir: &Path,
        cache_lock: CacheOperationLockGuard,
    ) -> Result<Self> {
        if !cache_dir.exists() {
            std::fs::create_dir_all(cache_dir).with_context(|| {
                format!(
                    "Failed to create Antigravity cache directory at {}",
                    cache_dir.display()
                )
            })?;
        }

        // Keep the OS-held exclusion out of the legacy PID file. On Windows,
        // locking `sync.lock` can make legacy readers fail and unlink it.
        let os_path = cache_dir.join("sync.os.lock");
        let lock_path = cache_dir.join("sync.lock");
        let os_file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&os_path)
            .with_context(|| {
                format!(
                    "Failed to open Antigravity OS sync lock at {}",
                    os_path.display()
                )
            })?;

        match os_file.try_lock_exclusive() {
            Ok(()) => {}
            Err(err) if crate::commands::autosubmit::is_lock_contention(&err) => {
                // Name the owner when the recorded pid is still alive. A pid
                // left by a crashed run would only mislead, and the lock is
                // already ours to wait on either way.
                let owner = read_sync_lock(&lock_path)
                    .filter(|(pid, _)| pid_is_alive(*pid))
                    .map(|(pid, _)| format!(" (pid {pid})"))
                    .unwrap_or_default();
                anyhow::bail!("Another tokscale antigravity sync is in progress{owner}; aborting");
            }
            Err(err) => {
                return Err(
                    anyhow::Error::new(err).context("Failed to acquire Antigravity sync lock")
                );
            }
        }

        // Serialize new-format publication before creating the legacy-visible
        // record. A contender that loses the OS lock has not created any PID
        // file to strand, and normal release removes the PID file before
        // releasing this companion lock.
        let record = publish_legacy_readable_lock(&lock_path)?;

        Ok(SyncLockGuard {
            _cache_lock: cache_lock,
            _os_file: os_file,
            path: lock_path,
            record,
        })
    }
}

/// Atomically publishes a complete record that old binaries recognize before
/// any new binary attempts the OS lock. Existing paths are never reclaimed:
/// a legacy process can replace them between observation and unlink.
fn publish_legacy_readable_lock(lock_path: &Path) -> Result<String> {
    if lock_path.exists() {
        return Err(existing_sync_lock_error(lock_path));
    }

    let temp_path = lock_path.with_extension(format!(
        "lock.{}.{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let mut temp = std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&temp_path)
        .with_context(|| {
            format!(
                "Failed to prepare Antigravity sync lock at {}",
                temp_path.display()
            )
        })?;
    writeln!(
        temp,
        "{} {}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0)
    )?;
    drop(temp);
    let record = std::fs::read_to_string(&temp_path)?;

    let published = fs::hard_link(&temp_path, lock_path);
    let _ = fs::remove_file(&temp_path);
    match published {
        Ok(()) => Ok(record),
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
            let owner = read_sync_lock(lock_path)
                .filter(|(pid, _)| pid_is_alive(*pid))
                .map(|(pid, _)| format!(" (pid {pid})"))
                .unwrap_or_default();
            anyhow::bail!("Another tokscale antigravity sync is in progress{owner}; aborting")
        }
        Err(err) => {
            Err(anyhow::Error::new(err)
                .context("Failed to publish Antigravity sync lock atomically"))
        }
    }
}

fn existing_sync_lock_error(lock_path: &Path) -> anyhow::Error {
    if let Some((pid, _)) = read_sync_lock(lock_path).filter(|(pid, _)| pid_is_alive(*pid)) {
        anyhow::anyhow!(
            "Another tokscale Antigravity sync may be in progress (pid {pid}); do not remove '{}' until that process has stopped. If it has stopped, remove '{}' and retry.",
            lock_path.display(),
            lock_path.display()
        )
    } else {
        anyhow::anyhow!(
            "Antigravity sync lock at '{}' already exists. To avoid overlapping a possible active sync during a rolling upgrade, tokscale will not replace it automatically. Confirm no tokscale Antigravity sync is running, then remove '{}' and retry.",
            lock_path.display(),
            lock_path.display()
        )
    }
}

impl Drop for SyncLockGuard {
    fn drop(&mut self) {
        // The companion OS lock remains held while deleting. New-format
        // contenders cannot publish until this record has gone, and the
        // comparison prevents deleting an unexpected successor.
        if std::fs::read_to_string(&self.path).ok().as_deref() == Some(&self.record) {
            let _ = fs::remove_file(&self.path);
        }
    }
}

fn read_sync_lock(path: &Path) -> Option<(u32, u64)> {
    let contents = std::fs::read_to_string(path).ok()?;
    let mut parts = contents.split_whitespace();
    let pid = parts.next()?.parse::<u32>().ok()?;
    let timestamp = parts.next()?.parse::<u64>().ok()?;
    Some((pid, timestamp))
}

pub fn load_antigravity_manifest() -> Result<AntigravityManifest> {
    let manifest_path = get_antigravity_manifest_path()?;
    if !manifest_path.exists() {
        return Ok(AntigravityManifest::default());
    }

    let content = fs::read_to_string(&manifest_path).with_context(|| {
        format!(
            "Failed to read Antigravity manifest at {}",
            manifest_path.display()
        )
    })?;

    let manifest = match serde_json::from_str::<AntigravityManifest>(&content) {
        Ok(manifest) => manifest,
        Err(err) => {
            let backup_path = backup_corrupted_manifest(&manifest_path);
            eprintln!(
                "Warning: Antigravity manifest at {} is corrupted: {err}; starting fresh{}",
                manifest_path.display(),
                backup_path
                    .map(|p| format!(" (moved aside to {})", p.display()))
                    .unwrap_or_default()
            );
            return Ok(AntigravityManifest::default());
        }
    };

    if manifest.version > ANTIGRAVITY_MANIFEST_VERSION {
        anyhow::bail!(
            "Manifest from a newer tokscale version detected; refusing to overwrite (got version {}, supported {})",
            manifest.version,
            ANTIGRAVITY_MANIFEST_VERSION
        );
    }

    if manifest.version < ANTIGRAVITY_MANIFEST_VERSION {
        eprintln!(
            "Info: Antigravity manifest at {} is at version {} (current {}); starting fresh",
            manifest_path.display(),
            manifest.version,
            ANTIGRAVITY_MANIFEST_VERSION
        );
        return Ok(AntigravityManifest::default());
    }

    Ok(manifest)
}

fn backup_corrupted_manifest(manifest_path: &Path) -> Option<PathBuf> {
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let file_name = manifest_path.file_name()?.to_string_lossy().to_string();
    let backup_name = format!("{file_name}.corrupt-{timestamp}");
    let backup_path = manifest_path.with_file_name(backup_name);
    fs::rename(manifest_path, &backup_path).ok()?;
    Some(backup_path)
}

pub fn save_antigravity_manifest(manifest: &AntigravityManifest) -> Result<()> {
    ensure_config_dir()?;
    let manifest_path = get_antigravity_manifest_path()?;
    let json = serde_json::to_string_pretty(manifest)?;
    atomic_write_file(&manifest_path, &json)
}

pub fn write_session_artifact(session_id: &str, contents: &str) -> Result<PathBuf> {
    let file_name = session_artifact_file_stem(session_id);
    let path = get_antigravity_sessions_dir()?.join(format!("{}.jsonl", file_name));
    atomic_write_file(&path, contents)?;
    Ok(path)
}

fn to_relative_artifact_path(path: &Path) -> Result<String> {
    Ok(path
        .strip_prefix(get_antigravity_cache_dir()?)
        .map(|value| value.to_string_lossy().to_string())
        .unwrap_or_else(|_| path.to_string_lossy().to_string()))
}

fn delete_artifact_relative_path(relative_path: &str) -> Result<bool> {
    let artifact_path = resolve_cache_relative_artifact_path(relative_path)?;
    if artifact_path.exists() {
        fs::remove_file(&artifact_path)?;
        return Ok(true);
    }
    Ok(false)
}

/// Rewrite `\` to `/` so a stored path parses the same way on every platform.
///
/// `to_relative_artifact_path` renders with `Path::to_string_lossy`, so a
/// manifest written on Windows records `sessions\<id>.jsonl`. Normalising here
/// also tightens the Unix side: `Path` does not treat `\` as a separator
/// there, so `..\..\escape.jsonl` would otherwise reach the traversal check
/// below as one innocuous file name.
///
/// Safe against false positives because `sanitize_session_id` replaces every
/// character outside `[A-Za-z0-9._-]` with `-`, so a generated artifact name
/// can never legitimately contain a backslash.
///
/// `stale_relative_paths` keys its comparison through this same function.
/// Normalising only at deletion made the two disagree about which entries name
/// the same file, and deletion runs after the manifest has been written.
fn normalize_artifact_path_separators(relative_path: &str) -> String {
    relative_path.replace('\\', "/")
}

fn resolve_cache_relative_artifact_path(relative_path: &str) -> Result<PathBuf> {
    let normalized = normalize_artifact_path_separators(relative_path);
    let relative = Path::new(&normalized);
    if relative.is_absolute() {
        anyhow::bail!("Artifact path must stay within cache root");
    }

    if relative.components().any(|component| {
        matches!(
            component,
            std::path::Component::ParentDir
                | std::path::Component::RootDir
                | std::path::Component::Prefix(_)
        )
    }) {
        anyhow::bail!("Artifact path must stay within cache root");
    }

    let path_text = relative.to_string_lossy();
    if !path_text.starts_with("sessions/") || !path_text.ends_with(".jsonl") {
        anyhow::bail!("Artifact path must point to a session artifact");
    }

    let cache_dir = get_antigravity_cache_dir()?;
    let candidate = cache_dir.join(relative);

    let canonical_root = cache_dir
        .canonicalize()
        .unwrap_or_else(|_| cache_dir.clone());
    let canonical_sessions = canonical_root.join("sessions");

    if candidate.exists() {
        let canonical_candidate = candidate.canonicalize().with_context(|| {
            format!(
                "Failed to canonicalize artifact path {}",
                candidate.display()
            )
        })?;
        if !canonical_candidate.starts_with(&canonical_sessions) {
            anyhow::bail!("Artifact path must stay within sessions cache root");
        }
        return Ok(canonical_candidate);
    }

    Ok(candidate)
}

#[cfg(test)]
pub fn delete_session_artifact(relative_path: &str) -> Result<bool> {
    delete_artifact_relative_path(relative_path)
}

fn sanitize_session_id(session_id: &str) -> String {
    let sanitized: String = session_id
        .trim()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.' {
                c
            } else {
                '-'
            }
        })
        .collect();

    let trimmed = sanitized.trim_matches('-');
    if trimmed.is_empty() {
        "session".to_string()
    } else {
        trimmed.to_string()
    }
}

fn session_artifact_file_stem(session_id: &str) -> String {
    use sha2::{Digest, Sha256};

    let sanitized = sanitize_session_id(session_id);
    let hash = Sha256::digest(session_id.as_bytes());
    let hash_prefix = format!("{:x}", hash);
    format!("{}-{}", sanitized, &hash_prefix[..16])
}

/// Opens this session's cached artifact for reading, or `None` when there is
/// nothing readable at its path.
///
/// The `is_file` check matters: `File::open` succeeds on a directory, and
/// `BufReader::lines` on that handle yields `Err(EISDIR)` on every call
/// without ever terminating.
fn open_cached_artifact(session_id: &str) -> Option<BufReader<fs::File>> {
    let sessions_dir = get_antigravity_sessions_dir().ok()?;
    let file_name = session_artifact_file_stem(session_id);
    let path = sessions_dir.join(format!("{}.jsonl", file_name));
    if !path.is_file() {
        return None;
    }
    fs::File::open(&path).ok().map(BufReader::new)
}

/// The `usage` records in a cached artifact, in file order.
///
/// Reading stops at the first read error instead of skipping it: a
/// persistent error (`EISDIR`, `EIO`) is returned again on every subsequent
/// read, so skipping it would loop forever. tokscale writes these artifacts
/// itself, so a line that fails to parse is still skipped individually.
fn cached_artifact_usage_lines(reader: impl BufRead) -> impl Iterator<Item = Value> {
    reader
        .lines()
        .map_while(Result::ok)
        .filter_map(|line| {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                return None;
            }
            serde_json::from_str::<Value>(trimmed).ok()
        })
        .filter(|value| value.get("type").and_then(Value::as_str) == Some("usage"))
}

fn cached_artifact_has_timestamps(session_id: &str) -> bool {
    let Some(reader) = open_cached_artifact(session_id) else {
        return false;
    };
    cached_artifact_usage_lines(reader).any(|value| {
        value
            .get("timestamp")
            .and_then(parse_timestamp_value)
            .is_some()
    })
}

/// Usage timestamps already recorded in this session's cached artifact, keyed
/// like [`usage_timestamps_from_trajectory`] so the normaliser falls back to
/// them per usage identity (`response:<id>` and `message:<id>`; the artifact
/// records both).
///
/// This is what survives a failed trajectory enrichment. Regenerating from
/// metadata alone would reset every enriched timestamp to null, while keeping
/// the whole cached artifact would drop any usage the session gained since;
/// for a trajectory that stays over the RPC body cap, that is every sync.
/// Recovering per response keeps the old timestamps and admits the new usage,
/// each exactly once.
fn cached_usage_timestamps(session_id: &str) -> HashMap<String, i64> {
    let mut timestamps = HashMap::new();
    let Some(reader) = open_cached_artifact(session_id) else {
        return timestamps;
    };
    for value in cached_artifact_usage_lines(reader) {
        if let Some(timestamp) = value.get("timestamp").and_then(parse_timestamp_value) {
            insert_usage_timestamp(&mut timestamps, &value, timestamp);
        }
    }
    timestamps
}

fn cached_manifest_session_entry(
    session_id: &str,
    last_modified_ms: Option<i64>,
    connection_fingerprint: &str,
) -> Option<ManifestSessionEntry> {
    if !cached_artifact_has_timestamps(session_id) {
        return None;
    }
    let sessions_dir = get_antigravity_sessions_dir().ok()?;
    let file_name = session_artifact_file_stem(session_id);
    let path = sessions_dir.join(format!("{}.jsonl", file_name));
    let relative_path = to_relative_artifact_path(&path).ok()?;
    let contents = fs::read_to_string(&path).ok()?;
    let artifact_hash = {
        use sha2::{Digest, Sha256};
        let mut hasher = Sha256::new();
        hasher.update(contents.as_bytes());
        Some(format!("sha256:{:x}", hasher.finalize()))
    };
    let step_count = contents.lines().filter(|l| !l.trim().is_empty()).count();
    Some(ManifestSessionEntry {
        session_id: session_id.to_string(),
        artifact_path: relative_path,
        last_modified_ms,
        step_count: i32::try_from(step_count).ok(),
        connection_fingerprint: connection_fingerprint.to_string(),
        artifact_hash,
    })
}

fn atomic_write_file(path: &Path, contents: &str) -> Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| anyhow::anyhow!("Invalid cache path"))?;
    if !parent.exists() {
        fs::create_dir_all(parent)?;
    }

    let temp_name = format!(
        ".tmp-{}-{}",
        path.file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("antigravity"),
        std::process::id()
    );
    let temp_path = parent.join(temp_name);

    #[cfg(unix)]
    {
        use std::fs::OpenOptions;
        use std::os::unix::fs::OpenOptionsExt;

        let mut file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&temp_path)?;
        file.write_all(contents.as_bytes())?;
    }

    #[cfg(not(unix))]
    {
        fs::write(&temp_path, contents)?;
    }

    if let Err(err) = tokscale_core::fs_atomic::replace_file(&temp_path, path) {
        let _ = fs::remove_file(&temp_path);
        return Err(anyhow::anyhow!(
            "Failed to persist file atomically (temp: {}, final: {}): {}",
            temp_path.display(),
            path.display(),
            err
        ));
    }

    Ok(())
}

fn bool_label(value: bool) -> &'static str {
    if value {
        "yes"
    } else {
        "no"
    }
}

pub fn detect_antigravity_connections() -> Result<Vec<AntigravityConnection>> {
    let mut candidates = detect_process_candidates()?;
    #[cfg(unix)]
    candidates.extend(daemon_connection_candidates()?);
    let mut connections = Vec::new();

    for candidate in candidates {
        let ports = candidate_probe_ports(&candidate, find_listening_ports(candidate.pid)?);
        for port in ports {
            if probe_heartbeat(candidate.pid, port, &candidate.csrf_token) {
                connections.push(AntigravityConnection {
                    pid: candidate.pid,
                    port,
                    csrf_token: candidate.csrf_token.clone(),
                    fingerprint: format!("pid:{}:port:{}", candidate.pid, port),
                });
                break;
            }
        }
    }

    connections.sort_by(|left, right| {
        right
            .pid
            .cmp(&left.pid)
            .then_with(|| left.port.cmp(&right.port))
    });
    connections.dedup_by(|left, right| left.pid == right.pid && left.port == right.port);

    Ok(connections)
}

fn candidate_probe_ports(candidate: &ProcessCandidate, mut ports: Vec<u16>) -> Vec<u16> {
    if let Some(declared_port) = candidate.declared_port {
        ports.retain(|port| *port != declared_port);
        // The hub listens on adjacent HTTP and HTTPS ports. Prefer the
        // protocol named by its connection record over numeric port order.
        ports.insert(0, declared_port);
    }

    ports.sort_unstable_by(|left, right| {
        (Some(*left) != candidate.declared_port, *left)
            .cmp(&(Some(*right) != candidate.declared_port, *right))
    });
    ports.dedup();
    ports
}

fn detect_process_candidates() -> Result<Vec<ProcessCandidate>> {
    #[cfg(target_os = "windows")]
    {
        detect_windows_process_candidates()
    }

    #[cfg(not(target_os = "windows"))]
    {
        detect_unix_process_candidates()
    }
}

#[cfg(not(target_os = "windows"))]
fn detect_unix_process_candidates() -> Result<Vec<ProcessCandidate>> {
    let output = run_command("ps", &["-ww", "-eo", "pid,ppid,args"])?;
    let mut candidates = Vec::new();

    for line in output.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        let parts: Vec<&str> = trimmed.split_whitespace().collect();
        if parts.len() < 3 {
            continue;
        }

        let Ok(pid) = parts[0].parse::<u32>() else {
            continue;
        };
        let Ok(ppid) = parts[1].parse::<u32>() else {
            continue;
        };
        let command = parts[2..].join(" ");
        if !is_antigravity_process(&command) {
            continue;
        }

        // Defense-in-depth: a same-user process can advertise matching CLI
        // args to poison cache discovery. When exe-path introspection is
        // available, accept the candidate only if the binary path looks
        // like a language server or an antigravity binary, since
        // `is_antigravity_process` already validated the antigravity
        // affiliation via argv (e.g. `--app_data_dir antigravity` invoked
        // against a generic `language_server` binary). Default to true on
        // platforms where exe-path lookup is unavailable so detection does
        // not regress.
        let exe_ok = process_executable_path(pid)
            .map(|path| {
                let lower = path.to_string_lossy().to_lowercase();
                lower.contains("antigravity") || lower.contains("language_server")
            })
            .unwrap_or(true);
        if !exe_ok {
            continue;
        }

        // Antigravity IDE 2.38+ hub language servers receive their CSRF token
        // on stdin (`--read_host_bridge_token_from_stdin`) instead of argv, so
        // argv extraction alone finds no token and the server is skipped.
        // Fall back to the token recorded in the candidate's own environment.
        let csrf_token = match extract_csrf_token(&command) {
            Some(token) => token,
            None => match process_env_csrf_token(pid) {
                Some(token) => token,
                None => continue,
            },
        };
        let declared_port = extract_declared_port(&command);

        candidates.push(ProcessCandidate {
            pid,
            ppid,
            declared_port,
            csrf_token,
        });
    }

    candidates.sort_by(|left, right| {
        right
            .pid
            .cmp(&left.pid)
            .then_with(|| right.ppid.cmp(&left.ppid))
            .then_with(|| right.declared_port.cmp(&left.declared_port))
    });
    candidates.dedup_by(|left, right| left.pid == right.pid);

    Ok(candidates)
}

#[cfg(target_os = "windows")]
fn detect_windows_process_candidates() -> Result<Vec<ProcessCandidate>> {
    let script = "$ErrorActionPreference = 'Stop'; Get-CimInstance Win32_Process | Select-Object ProcessId,ParentProcessId,ExecutablePath,CommandLine | ConvertTo-Json -Compress";
    let output = run_windows_powershell(script)?;
    if output.trim().is_empty() {
        anyhow::bail!(
            "Windows process discovery returned no data; cannot discover Antigravity language servers"
        );
    }
    parse_windows_process_candidates(&output)
}

#[cfg(any(test, target_os = "windows"))]
fn parse_windows_process_candidates(output: &str) -> Result<Vec<ProcessCandidate>> {
    let value: Value = serde_json::from_str(output.trim())
        .context("Failed to parse Windows process discovery JSON")?;
    let items: Vec<&Value> = match &value {
        Value::Array(values) => values.iter().collect(),
        Value::Object(_) => vec![&value],
        Value::Null => Vec::new(),
        _ => {
            anyhow::bail!("Windows process discovery JSON must be an object or array");
        }
    };
    let mut candidates = Vec::new();

    for item in items {
        let Some(pid) = item
            .get("ProcessId")
            .and_then(Value::as_u64)
            .and_then(|value| u32::try_from(value).ok())
        else {
            continue;
        };
        let ppid = item
            .get("ParentProcessId")
            .and_then(Value::as_u64)
            .and_then(|value| u32::try_from(value).ok())
            .unwrap_or(0);
        let command = item
            .get("CommandLine")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if !is_antigravity_process(command) {
            continue;
        }

        let executable_path = item.get("ExecutablePath").and_then(Value::as_str);
        if !windows_candidate_executable_ok(executable_path, command) {
            continue;
        }

        let Some(csrf_token) = extract_csrf_token(command) else {
            continue;
        };
        let declared_port = extract_declared_port(command);

        candidates.push(ProcessCandidate {
            pid,
            ppid,
            declared_port,
            csrf_token,
        });
    }

    candidates.sort_by(|left, right| {
        right
            .pid
            .cmp(&left.pid)
            .then_with(|| right.ppid.cmp(&left.ppid))
            .then_with(|| right.declared_port.cmp(&left.declared_port))
    });
    candidates.dedup_by(|left, right| left.pid == right.pid);

    Ok(candidates)
}

#[cfg(any(test, target_os = "windows"))]
fn windows_candidate_executable_ok(executable_path: Option<&str>, command: &str) -> bool {
    executable_path
        .filter(|path| !path.trim().is_empty())
        .map(executable_path_looks_antigravity)
        .unwrap_or_else(|| command_line_executable_looks_antigravity(command))
}

#[cfg(any(test, target_os = "windows"))]
fn executable_path_looks_antigravity(path: &str) -> bool {
    let lower = path.to_lowercase();
    lower.contains("antigravity") || lower.contains("language_server")
}

#[cfg(any(test, target_os = "windows"))]
fn command_line_executable_looks_antigravity(command: &str) -> bool {
    let first = command
        .trim_start()
        .strip_prefix('"')
        .and_then(|rest| rest.split('"').next())
        .unwrap_or_else(|| command.split_whitespace().next().unwrap_or_default());
    executable_path_looks_antigravity(first)
}

fn is_antigravity_process(command: &str) -> bool {
    let lower = command.to_lowercase();
    (lower.contains("language_server")
        && (lower.contains("antigravity") || lower.contains("--app_data_dir antigravity")))
        || lower.contains("/antigravity/")
        || lower.contains("\\antigravity\\")
}

#[cfg(not(target_os = "windows"))]
fn process_executable_path(pid: u32) -> Option<PathBuf> {
    #[cfg(target_os = "linux")]
    {
        let link = format!("/proc/{pid}/exe");
        std::fs::read_link(&link).ok()
    }
    #[cfg(target_os = "macos")]
    {
        let pid_str = pid.to_string();
        let output = run_command("lsof", &["-p", &pid_str, "-Fn"]).ok()?;
        for line in output.lines() {
            if let Some(rest) = line.strip_prefix('n') {
                if rest.contains(".app/Contents/MacOS/") {
                    return Some(PathBuf::from(rest));
                }
            }
        }
        None
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = pid;
        None
    }
}

fn extract_csrf_token(command: &str) -> Option<String> {
    let token = extract_flag_value(command, "--csrf_token")?;
    if token.len() >= 32 && token.chars().all(|ch| ch.is_ascii_hexdigit() || ch == '-') {
        Some(token)
    } else {
        None
    }
}

/// Reads a CSRF token from a candidate process environment on Linux.
///
/// The hub language server keeps the token that answers its loopback RPC in
/// `ANTIGRAVITY_SERVER_CSRF_TOKEN`; `agy`-spawned agent shells also carry
/// `ANTIGRAVITY_CSRF_TOKEN`. The value is validated with the same rules as an
/// argv token so unrelated environment content cannot pose as a candidate.
#[cfg(target_os = "linux")]
fn process_env_csrf_token(pid: u32) -> Option<String> {
    let environ = std::fs::read(format!("/proc/{pid}/environ")).ok()?;
    for name in ["ANTIGRAVITY_SERVER_CSRF_TOKEN", "ANTIGRAVITY_CSRF_TOKEN"] {
        let prefix = format!("{name}=");
        let token = environ
            .split(|byte| *byte == 0)
            .filter_map(|entry| std::str::from_utf8(entry).ok())
            .find_map(|entry| entry.strip_prefix(&prefix).map(str::to_string));
        if let Some(token) = token {
            if token.len() >= 32 && token.chars().all(|ch| ch.is_ascii_hexdigit() || ch == '-') {
                return Some(token);
            }
        }
    }
    None
}

#[cfg(not(target_os = "linux"))]
fn process_env_csrf_token(_pid: u32) -> Option<String> {
    None
}

fn extract_declared_port(command: &str) -> Option<u16> {
    extract_flag_value(command, "--extension_server_port")?
        .parse::<u16>()
        .ok()
}

fn extract_flag_value(command: &str, flag: &str) -> Option<String> {
    let compact = format!("{}=", flag);
    if let Some(idx) = command.find(&compact) {
        let rest = &command[idx + compact.len()..];
        return rest
            .split_whitespace()
            .next()
            .map(|value| value.to_string());
    }

    let idx = command.find(flag)?;
    let rest = &command[idx + flag.len()..];
    rest.split_whitespace()
        .find(|value| !value.is_empty())
        .map(|value| value.trim().to_string())
}

fn find_listening_ports(pid: u32) -> Result<Vec<u16>> {
    #[cfg(target_os = "windows")]
    {
        find_windows_listening_ports(pid)
    }

    #[cfg(not(target_os = "windows"))]
    {
        find_unix_listening_ports(pid)
    }
}

#[cfg(not(target_os = "windows"))]
fn find_unix_listening_ports(pid: u32) -> Result<Vec<u16>> {
    let pid_str = pid.to_string();
    let mut ports = run_port_query(
        "lsof",
        "lsof",
        &["-Pan", "-p", &pid_str, "-iTCP", "-sTCP:LISTEN"],
    )?;

    if ports.is_empty() {
        ports = run_port_query("lsof", "lsof", &["-Pan", "-p", &pid_str, "-i"])?;
    }

    ports.sort_unstable();
    ports.dedup();
    Ok(ports)
}

#[cfg(target_os = "windows")]
fn find_windows_listening_ports(pid: u32) -> Result<Vec<u16>> {
    let output = run_command_required("netstat", &["-ano", "-p", "TCP"])
        .context("Failed to discover Windows TCP listeners with netstat")?;
    Ok(parse_windows_netstat_ports(&output, pid))
}

#[cfg(any(test, target_os = "windows"))]
fn parse_windows_netstat_ports(output: &str, pid: u32) -> Vec<u16> {
    let mut ports = Vec::new();
    let pid_text = pid.to_string();

    for line in output.lines() {
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() < 5 {
            continue;
        }
        if !parts[0].eq_ignore_ascii_case("TCP") {
            continue;
        }
        if !parts[3].eq_ignore_ascii_case("LISTENING") || parts[4] != pid_text {
            continue;
        }
        if let Some(port) = parse_port_from_windows_address(parts[1]) {
            ports.push(port);
        }
    }

    ports.sort_unstable();
    ports.dedup();
    ports
}

#[cfg(any(test, target_os = "windows"))]
fn parse_port_from_windows_address(address: &str) -> Option<u16> {
    let (_, port) = address.rsplit_once(':')?;
    port.parse::<u16>().ok()
}

#[cfg(not(target_os = "windows"))]
fn run_port_query(program: &str, warning_label: &str, args: &[&str]) -> Result<Vec<u16>> {
    match run_command(program, args) {
        Ok(output) => Ok(parse_ports(&output)),
        Err(err) if is_command_not_found(&err) => {
            eprintln!(
                "Warning: {} is unavailable; skipping port discovery",
                warning_label
            );
            Ok(Vec::new())
        }
        Err(err) => Err(err),
    }
}

fn is_command_not_found(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        cause
            .downcast_ref::<std::io::Error>()
            .is_some_and(|io| io.kind() == std::io::ErrorKind::NotFound)
    })
}

#[cfg(not(target_os = "windows"))]
fn parse_ports(output: &str) -> Vec<u16> {
    let mut ports = Vec::new();
    for line in output.lines() {
        if let Some(port) = parse_port_from_line(line) {
            ports.push(port);
        }
    }
    ports
}

#[cfg(not(target_os = "windows"))]
fn parse_port_from_line(line: &str) -> Option<u16> {
    for token in line.split_whitespace() {
        if let Some(port) = token
            .strip_prefix("127.0.0.1:")
            .or_else(|| token.strip_prefix("localhost:"))
            .or_else(|| token.strip_prefix("*:"))
            .or_else(|| token.strip_prefix("::1:"))
        {
            let cleaned = port.trim_end_matches("(LISTEN)").trim_end_matches(',');
            if let Ok(parsed) = cleaned.parse::<u16>() {
                return Some(parsed);
            }
        }
    }

    if let Some(idx) = line.rfind(':') {
        let rest = line[idx + 1..].trim();
        let digits: String = rest.chars().take_while(|ch| ch.is_ascii_digit()).collect();
        if !digits.is_empty() {
            return digits.parse::<u16>().ok();
        }
    }

    None
}

fn probe_heartbeat(pid: u32, port: u16, csrf_token: &str) -> bool {
    // On a new port, a plaintext request makes TLS-only agy listeners log an
    // error in the user's terminal. Reuse a known transport across refreshes.
    let transports = match cached_rpc_transport(pid, port) {
        Some(RpcTransport::PlainHttp) => [RpcTransport::PlainHttp, RpcTransport::Https],
        _ => [RpcTransport::Https, RpcTransport::PlainHttp],
    };
    for transport in transports {
        let answered = match transport {
            RpcTransport::Https => probe_https_heartbeat(port, csrf_token),
            RpcTransport::PlainHttp => probe_plain_http_heartbeat(port, csrf_token),
        };
        if answered {
            remember_rpc_transport(pid, port, transport);
            return true;
        }
    }

    false
}

fn probe_https_heartbeat(port: u16, csrf_token: &str) -> bool {
    let connection = AntigravityConnection {
        pid: 0,
        port,
        csrf_token: csrf_token.to_string(),
        fingerprint: format!("port:{port}"),
    };
    let body = serde_json::json!({ "uuid": "00000000-0000-0000-0000-000000000000" });
    let Ok(response) = https_rpc_request(&connection, "Heartbeat", &body, DEFAULT_RPC_TIMEOUT)
    else {
        return false;
    };
    if !heartbeat_value_looks_well_formed(&response) {
        return false;
    }

    true
}

fn probe_plain_http_heartbeat(port: u16, csrf_token: &str) -> bool {
    let Ok(mut stream) = TcpStream::connect(("127.0.0.1", port)) else {
        return false;
    };

    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));

    let body = r#"{"uuid":"00000000-0000-0000-0000-000000000000"}"#;
    let request = format!(
        "POST /exa.language_server_pb.LanguageServerService/Heartbeat HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnect-Protocol-Version: 1\r\nX-Codeium-Csrf-Token: {}\r\nConnection: close\r\n\r\n{}",
        port,
        body.len(),
        csrf_token,
        body
    );

    if stream.write_all(request.as_bytes()).is_err() {
        return false;
    }

    let mut reader = BufReader::new(stream);
    let mut status_line = String::new();
    if reader.read_line(&mut status_line).is_err() {
        return false;
    }

    let status_ok = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|value| value.parse::<u16>().ok())
        .is_some_and(|status| status == 200);
    if !status_ok {
        return false;
    }

    loop {
        let mut header = String::new();
        if reader.read_line(&mut header).is_err() {
            return false;
        }
        if header.trim().is_empty() {
            break;
        }
    }

    let mut buffer = String::new();
    let _ = reader
        .by_ref()
        .take(MAX_IDENTITY_PROBE_BYTES as u64)
        .read_to_string(&mut buffer);

    if !heartbeat_response_looks_well_formed(&buffer) {
        return false;
    }

    probe_endpoint_identity(port, csrf_token)
}

fn heartbeat_value_looks_well_formed(value: &Value) -> bool {
    value.is_object() || value.is_array()
}

fn heartbeat_response_looks_well_formed(body: &str) -> bool {
    let trimmed = body.trim_start();
    let json_start = trimmed.find(['{', '[']).map(|idx| &trimmed[idx..]);
    let Some(slice) = json_start else {
        return false;
    };
    serde_json::from_str::<Value>(slice).is_ok()
}

fn probe_endpoint_identity(port: u16, csrf_token: &str) -> bool {
    for method in [
        "GetCascadeTrajectoryGeneratorMetadata",
        "GetAllCascadeTrajectories",
    ] {
        if let Some(body) = identity_probe_request(port, csrf_token, method) {
            if response_contains_antigravity_marker(&body) {
                return true;
            }
        }
    }
    false
}

fn identity_probe_request(port: u16, csrf_token: &str, method: &str) -> Option<String> {
    if let Some(body) = plain_http_identity_probe_request(port, csrf_token, method) {
        return Some(body);
    }

    https_identity_probe_request(port, csrf_token, method)
}

fn https_identity_probe_request(port: u16, csrf_token: &str, method: &str) -> Option<String> {
    let connection = AntigravityConnection {
        pid: 0,
        port,
        csrf_token: csrf_token.to_string(),
        fingerprint: format!("port:{port}"),
    };
    let response = https_rpc_request(
        &connection,
        method,
        &serde_json::json!({}),
        DEFAULT_RPC_TIMEOUT,
    )
    .ok()?;
    serde_json::to_string(&response).ok()
}

fn plain_http_identity_probe_request(port: u16, csrf_token: &str, method: &str) -> Option<String> {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).ok()?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));

    let body = r#"{}"#;
    let request = format!(
        "POST /exa.language_server_pb.LanguageServerService/{} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnect-Protocol-Version: 1\r\nX-Codeium-Csrf-Token: {}\r\nConnection: close\r\n\r\n{}",
        method,
        port,
        body.len(),
        csrf_token,
        body
    );

    if stream.write_all(request.as_bytes()).is_err() {
        return None;
    }

    let mut reader = BufReader::new(stream);
    let mut status_line = String::new();
    if reader.read_line(&mut status_line).is_err() {
        return None;
    }

    let status_ok = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|value| value.parse::<u16>().ok())
        .is_some_and(|status| status == 200);

    let mut content_length: Option<usize> = None;
    let mut chunked = false;
    loop {
        let mut header = String::new();
        if reader.read_line(&mut header).is_err() {
            return None;
        }
        let trimmed = header.trim();
        if trimmed.is_empty() {
            break;
        }

        let lower = trimmed.to_ascii_lowercase();
        if let Some(value) = lower.strip_prefix("content-length:") {
            content_length = value.trim().parse::<usize>().ok();
        }
        if lower.contains("transfer-encoding") && lower.contains("chunked") {
            chunked = true;
        }
    }

    if !status_ok {
        return None;
    }

    // RFC 7230 §3.3.3: when Transfer-Encoding is present, Content-Length MUST
    // be ignored. Check chunked first so a server that sets both headers is
    // decoded correctly.
    if chunked {
        return read_chunked_body_prefix(&mut reader, MAX_IDENTITY_PROBE_BYTES).ok();
    }

    if let Some(length) = content_length {
        let read_length = length.min(MAX_IDENTITY_PROBE_BYTES);
        let mut bytes = vec![0_u8; read_length];
        reader.read_exact(&mut bytes).ok()?;
        return String::from_utf8(bytes).ok();
    }

    let mut buffer = String::new();
    reader
        .by_ref()
        .take(MAX_IDENTITY_PROBE_BYTES as u64)
        .read_to_string(&mut buffer)
        .ok()?;
    Some(buffer)
}

fn response_contains_antigravity_marker(body: &str) -> bool {
    let trimmed = body.trim_start();
    let json_start = trimmed.find(['{', '[']);
    let Some(idx) = json_start else {
        return false;
    };
    let Ok(value) = serde_json::from_str::<Value>(&trimmed[idx..]) else {
        return prefix_contains_antigravity_marker(&trimmed[idx..]);
    };
    contains_antigravity_marker(&value)
}

fn prefix_contains_antigravity_marker(body: &str) -> bool {
    let trimmed = body.trim_start();
    if !trimmed.starts_with(['{', '[']) {
        return false;
    }

    [
        "\"cascadeId\"",
        "\"cascadeTrajectories\"",
        "\"trajectorySummaries\"",
        "\"generatorMetadata\"",
        "\"serverInfo\"",
        "\"serverCapabilities\"",
    ]
    .iter()
    .any(|marker| {
        trimmed
            .split(marker)
            .skip(1)
            .any(|suffix| suffix.trim_start().starts_with(':'))
    })
}

fn contains_antigravity_marker(value: &Value) -> bool {
    const MARKERS: &[&str] = &[
        "cascadeId",
        "cascadeTrajectories",
        "trajectorySummaries",
        "generatorMetadata",
        "serverInfo",
        "serverCapabilities",
    ];
    match value {
        Value::Object(map) => {
            for (key, val) in map {
                if MARKERS.iter().any(|m| m.eq_ignore_ascii_case(key)) {
                    return true;
                }
                if contains_antigravity_marker(val) {
                    return true;
                }
            }
            false
        }
        Value::Array(items) => items.iter().any(contains_antigravity_marker),
        _ => false,
    }
}

// The IDE hub receives its CSRF token over stdin, but records its loopback
// listener in the daemon directory. The live-process and RPC identity checks
// below validate these records before they are used; no token is logged.
#[cfg(unix)]
fn daemon_connection_candidates() -> Result<Vec<ProcessCandidate>> {
    let mut records = Vec::new();
    for root in antigravity_data_roots()? {
        for entry in match fs::read_dir(root.join("daemon")) {
            Ok(entries) => entries,
            Err(_) => continue,
        } {
            let entry = match entry {
                Ok(entry) => entry,
                Err(_) => continue,
            };
            let path = entry.path();
            if !path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("hub_") && name.ends_with(".json"))
            {
                continue;
            }
            if let Some(candidate) = read_daemon_connection(&path) {
                let modified = entry
                    .metadata()
                    .and_then(|metadata| metadata.modified())
                    .unwrap_or(SystemTime::UNIX_EPOCH);
                records.push((modified, candidate));
            }
        }
    }
    records.sort_by_key(|record| std::cmp::Reverse(record.0));
    Ok(records
        .into_iter()
        .map(|(_, candidate)| candidate)
        .collect())
}

#[cfg(unix)]
fn read_daemon_connection(path: &Path) -> Option<ProcessCandidate> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    let metadata = fs::symlink_metadata(path).ok()?;
    if !metadata.is_file() || metadata.permissions().mode() & 0o077 != 0 {
        return None;
    }
    let uid = run_command("id", &["-u"])
        .ok()?
        .trim()
        .parse::<u32>()
        .ok()?;
    if metadata.uid() != uid {
        return None;
    }

    let value: Value = serde_json::from_str(&fs::read_to_string(path).ok()?).ok()?;
    let pid = value.get("pid")?.as_u64()?.try_into().ok()?;
    if !pid_is_alive(pid) {
        return None;
    }
    let csrf_token = validate_csrf_token(value.get("csrfToken")?.as_str()?)?;
    let declared_port: u16 = value
        .get("httpPort")
        .or_else(|| value.get("httpsPort"))?
        .as_u64()?
        .try_into()
        .ok()?;
    let https_port = value.get("httpsPort").and_then(Value::as_u64);
    if https_port != Some(declared_port.into()) {
        remember_rpc_transport(pid, declared_port, RpcTransport::PlainHttp);
    }
    Some(ProcessCandidate {
        pid,
        ppid: 0,
        declared_port: Some(declared_port),
        csrf_token,
    })
}

#[cfg(unix)]
fn validate_csrf_token(token: &str) -> Option<String> {
    (token.len() >= 32 && token.chars().all(|ch| ch.is_ascii_hexdigit() || ch == '-'))
        .then(|| token.to_string())
}

#[cfg(not(target_os = "windows"))]
fn run_command(program: &str, args: &[&str]) -> Result<String> {
    let output = run_command_output(program, args)?;

    if !output.status.success() && output.stdout.is_empty() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        eprintln!(
            "Warning: {} {} exited with status {}{}",
            program,
            args.join(" "),
            output.status,
            if stderr.trim().is_empty() {
                String::new()
            } else {
                format!(": {}", stderr.trim())
            }
        );
        return Ok(String::new());
    }

    Ok(String::from_utf8_lossy(&output.stdout).to_string())
}

#[cfg(target_os = "windows")]
fn run_command_required(program: &str, args: &[&str]) -> Result<String> {
    let output = run_command_output(program, args)?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        anyhow::bail!(
            "{} {} exited with status {}{}",
            program,
            args.join(" "),
            output.status,
            if stderr.trim().is_empty() {
                String::new()
            } else {
                format!(": {}", stderr.trim())
            }
        );
    }

    Ok(String::from_utf8_lossy(&output.stdout).to_string())
}

#[cfg(target_os = "windows")]
fn run_windows_powershell(script: &str) -> Result<String> {
    let args = [
        "-NoProfile",
        "-NonInteractive",
        "-ExecutionPolicy",
        "Bypass",
        "-Command",
        script,
    ];
    match run_command_required("powershell", &args) {
        Ok(output) => Ok(output),
        Err(err) if is_command_not_found(&err) => run_command_required("powershell.exe", &args),
        Err(err) => Err(err),
    }
}

/// Prevent Windows console windows from flashing when spawning helper
/// processes (`powershell`, `netstat`, `curl.exe`) from a headless GUI host;
/// `CREATE_NO_WINDOW` is not inherited by child processes.
#[cfg(target_os = "windows")]
fn hide_windows_console(cmd: &mut Command) {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    cmd.creation_flags(CREATE_NO_WINDOW);
}

fn run_command_output(program: &str, args: &[&str]) -> Result<std::process::Output> {
    let mut cmd = Command::new(program);
    cmd.args(args);
    #[cfg(target_os = "windows")]
    hide_windows_console(&mut cmd);
    let output = cmd
        .output()
        .with_context(|| format!("Failed to run {} {}", program, args.join(" ")))?;
    Ok(output)
}

fn list_trajectory_summaries_with_errors(
    connections: &[AntigravityConnection],
    deadline: Option<&SyncDeadline>,
) -> (Vec<TrajectorySummary>, Vec<anyhow::Error>) {
    let mut merged: HashMap<String, TrajectorySummary> = HashMap::new();
    let mut errors = Vec::new();

    for connection in connections {
        let response = match rpc_request_with_deadline(
            connection,
            "GetAllCascadeTrajectories",
            &serde_json::json!({}),
            deadline,
        ) {
            Ok(response) => response,
            Err(err) => {
                eprintln!(
                    "Warning: failed to list Antigravity trajectories for {}: {err:#}",
                    connection.fingerprint
                );
                errors.push(err);
                continue;
            }
        };

        for summary in normalize_trajectory_summaries(&response, &connection.fingerprint) {
            merge_summary(&mut merged, summary);
        }
    }

    let mut values: Vec<TrajectorySummary> = merged.into_values().collect();
    values.sort_by(|left, right| {
        right
            .last_modified_ms
            .unwrap_or_default()
            .cmp(&left.last_modified_ms.unwrap_or_default())
            .then_with(|| {
                right
                    .step_count
                    .unwrap_or_default()
                    .cmp(&left.step_count.unwrap_or_default())
            })
            .then_with(|| left.session_id.cmp(&right.session_id))
    });
    (values, errors)
}

fn merge_summary(merged: &mut HashMap<String, TrajectorySummary>, summary: TrajectorySummary) {
    match merged.get(&summary.session_id) {
        Some(existing) if !is_better_summary(&summary, existing) => {}
        _ => {
            merged.insert(summary.session_id.clone(), summary);
        }
    }
}

fn scan_filesystem_session_candidates() -> Result<Vec<SessionCandidate>> {
    let mut candidates: HashMap<String, SessionCandidate> = HashMap::new();

    for root in antigravity_data_roots()? {
        let brain_dir = root.join("brain");
        let conversations_dir = root.join("conversations");

        if brain_dir.exists() {
            for entry in fs::read_dir(&brain_dir)? {
                let entry = entry?;
                let path = entry.path();
                if !path.is_dir() {
                    continue;
                }

                let session_id = entry.file_name().to_string_lossy().to_string();
                if session_id.trim().is_empty() {
                    continue;
                }

                let modified = latest_modified_in_dir(&path)?;
                merge_candidate(
                    &mut candidates,
                    SessionCandidate {
                        session_id,
                        last_modified_ms: modified,
                        artifact_path: None,
                    },
                );
            }
        }

        if conversations_dir.exists() {
            for entry in fs::read_dir(&conversations_dir)? {
                let entry = entry?;
                let path = entry.path();
                if !path.is_file() || path.extension().and_then(|ext| ext.to_str()) != Some("pb") {
                    continue;
                }

                let Some(stem) = path.file_stem().and_then(|stem| stem.to_str()) else {
                    continue;
                };

                let modified = file_modified_ms(&path)?;
                merge_candidate(
                    &mut candidates,
                    SessionCandidate {
                        session_id: stem.to_string(),
                        last_modified_ms: modified,
                        artifact_path: None,
                    },
                );
            }
        }
    }

    let mut values: Vec<SessionCandidate> = candidates.into_values().collect();
    values.sort_by(|left, right| {
        right
            .last_modified_ms
            .unwrap_or_default()
            .cmp(&left.last_modified_ms.unwrap_or_default())
            .then_with(|| left.session_id.cmp(&right.session_id))
    });
    Ok(values)
}

fn merge_export_candidates(
    manifest: &AntigravityManifest,
    summaries: &[TrajectorySummary],
    filesystem: &[SessionCandidate],
) -> Vec<SessionCandidate> {
    let mut merged: HashMap<String, SessionCandidate> = HashMap::new();

    for summary in summaries {
        merge_candidate(
            &mut merged,
            SessionCandidate {
                session_id: summary.session_id.clone(),
                last_modified_ms: summary.last_modified_ms,
                artifact_path: None,
            },
        );
    }

    for candidate in filesystem {
        merge_candidate(&mut merged, candidate.clone());
    }

    for session in &manifest.sessions {
        merge_candidate(
            &mut merged,
            SessionCandidate {
                session_id: session.session_id.clone(),
                last_modified_ms: session.last_modified_ms,
                artifact_path: Some(session.artifact_path.clone()),
            },
        );
    }

    let mut values: Vec<SessionCandidate> = merged.into_values().collect();
    values.sort_by(|left, right| {
        right
            .last_modified_ms
            .unwrap_or_default()
            .cmp(&left.last_modified_ms.unwrap_or_default())
            .then_with(|| left.session_id.cmp(&right.session_id))
    });
    values
}

fn merge_candidate(target: &mut HashMap<String, SessionCandidate>, next: SessionCandidate) {
    match target.get(&next.session_id) {
        Some(existing)
            if existing.last_modified_ms.unwrap_or_default()
                > next.last_modified_ms.unwrap_or_default() => {}
        Some(existing)
            if existing.last_modified_ms == next.last_modified_ms
                && existing.artifact_path.is_some() => {}
        _ => {
            target.insert(next.session_id.clone(), next);
        }
    }
}

fn latest_modified_in_dir(path: &Path) -> Result<Option<i64>> {
    let mut latest = file_modified_ms(path)?;
    for entry in fs::read_dir(path)? {
        let entry = entry?;
        let modified = file_modified_ms(&entry.path())?;
        if modified.unwrap_or_default() > latest.unwrap_or_default() {
            latest = modified;
        }
    }
    Ok(latest)
}

fn file_modified_ms(path: &Path) -> Result<Option<i64>> {
    let Ok(metadata) = fs::metadata(path) else {
        return Ok(None);
    };
    let Ok(modified) = metadata.modified() else {
        return Ok(None);
    };
    let datetime = chrono::DateTime::<chrono::Utc>::from(modified);
    Ok(Some(datetime.timestamp_millis()))
}

fn find_summary_for_candidate<'a>(
    summaries: &'a [TrajectorySummary],
    session_id: &str,
) -> Option<&'a TrajectorySummary> {
    summaries
        .iter()
        .find(|summary| summary.session_id == session_id)
}

fn fetch_historical_session_artifact(
    session_id: &str,
    connections: &[AntigravityConnection],
    candidate: &SessionCandidate,
    budget: &mut TrajectoryEnrichmentBudget,
    deadline: Option<&SyncDeadline>,
) -> Result<Option<ManifestSessionEntry>> {
    let fallback_summary = TrajectorySummary {
        session_id: session_id.to_string(),
        last_modified_ms: candidate.last_modified_ms,
        step_count: None,
        connection_fingerprint: connections
            .first()
            .map(|connection| connection.fingerprint.clone())
            .unwrap_or_default(),
    };

    if let Some(artifact) =
        fetch_session_artifact(&fallback_summary, connections, budget, deadline)?
    {
        let path = write_session_artifact(session_id, &artifact.contents)?;
        return Ok(Some(ManifestSessionEntry {
            session_id: session_id.to_string(),
            artifact_path: to_relative_artifact_path(&path)?,
            last_modified_ms: artifact.last_modified_ms,
            step_count: artifact.step_count,
            connection_fingerprint: fallback_summary.connection_fingerprint,
            artifact_hash: artifact.artifact_hash,
        }));
    }

    Ok(None)
}

#[cfg(test)]
fn rpc_request(connection: &AntigravityConnection, method: &str, body: &Value) -> Result<Value> {
    rpc_request_with_deadline(connection, method, body, None)
}

fn rpc_request_with_deadline(
    connection: &AntigravityConnection,
    method: &str,
    body: &Value,
    deadline: Option<&SyncDeadline>,
) -> Result<Value> {
    // A port already known to speak TLS will never answer plaintext, so the
    // plaintext leg here is pure latency — see [`RpcTransport`].
    if cached_rpc_transport(connection.pid, connection.port) == Some(RpcTransport::Https) {
        return https_rpc_request(
            connection,
            method,
            body,
            rpc_timeout_for_deadline(deadline)?,
        )
        .with_context(|| format!("HTTPS RPC failed for Antigravity RPC {method}"));
    }

    match rpc_request_plain_http(
        connection,
        method,
        body,
        rpc_timeout_for_deadline(deadline)?,
    ) {
        Ok(value) => {
            remember_rpc_transport(connection.pid, connection.port, RpcTransport::PlainHttp);
            Ok(value)
        }
        Err(http_err) => {
            if is_rpc_cap_error(&http_err) {
                remember_rpc_transport(connection.pid, connection.port, RpcTransport::PlainHttp);
                return Err(http_err);
            }
            let value = https_rpc_request(
                connection,
                method,
                body,
                rpc_timeout_for_deadline(deadline)?,
            )
            .with_context(|| {
                format!(
                    "HTTP RPC failed ({http_err:#}); HTTPS fallback also failed for Antigravity RPC {method}"
                )
            })?;
            remember_rpc_transport(connection.pid, connection.port, RpcTransport::Https);
            Ok(value)
        }
    }
}

fn rpc_timeout_for_deadline(deadline: Option<&SyncDeadline>) -> Result<Duration> {
    match deadline {
        Some(deadline) => deadline.remaining_timeout(),
        None => Ok(DEFAULT_RPC_TIMEOUT),
    }
}

/// Argument vector for the Windows `curl.exe` RPC fallback.
///
/// Split out of the `cfg(windows)` caller so the two ordering rules it has to
/// satisfy are covered by the test suite on every host instead of only by the
/// Windows CI job.
///
/// `-q` has to be the first argument: curl applies `%USERPROFILE%\_curlrc`
/// (`~/.curlrc`) before it parses anything that comes later, so `-q` anywhere
/// else no longer suppresses it. An explicit `-K` is still honored after `-q`,
/// which is what keeps the CSRF header and the body on stdin.
///
/// `--noproxy "*"` bypasses proxy resolution for every host, including the
/// `HTTPS_PROXY` / `ALL_PROXY` environment variables curl would otherwise
/// obey. Without it a request aimed at the DesktopAgent on loopback can be
/// handed to a configured remote proxy together with the CSRF token and the
/// RPC body. The non-Windows path gets the same guarantee from `reqwest`'s
/// `.no_proxy()`.
#[cfg(test)]
fn windows_curl_rpc_args(url: &str) -> Vec<&str> {
    windows_curl_rpc_args_with_timeout(url, "10")
}

#[cfg(any(target_os = "windows", test))]
fn windows_curl_rpc_args_with_timeout<'a>(url: &'a str, max_time: &'a str) -> Vec<&'a str> {
    vec![
        // Must stay first, see above.
        "-q",
        "--noproxy",
        "*",
        "-k",
        "-sS",
        "--http1.1",
        "--max-time",
        max_time,
        "-X",
        "POST",
        url,
        "-H",
        "Content-Type: application/json",
        "-H",
        "Connect-Protocol-Version: 1",
        "-K",
        "-",
        "--write-out",
        "\\n%{http_code}",
    ]
}

/// Read at most `max_bytes + 1` bytes out of `reader`.
///
/// The ceiling is applied while the bytes are being read rather than to the
/// finished buffer, so a writer that keeps producing can never make this
/// allocate past the cap. The one byte of headroom is what separates a
/// response that exactly fills the cap from one that runs past it: the caller
/// rejects anything longer than `max_bytes`.
#[cfg(any(target_os = "windows", test))]
fn read_curl_stdout_with_cap<R: Read>(reader: R, max_bytes: usize) -> std::io::Result<Vec<u8>> {
    let mut body = Vec::new();
    reader.take(max_bytes as u64 + 1).read_to_end(&mut body)?;
    Ok(body)
}

/// Keep the first `max_bytes` of `reader`, then read the remainder to EOF and
/// throw it away.
///
/// Both halves are load-bearing. The buffer is bounded because this text only
/// ever reaches a diagnostic message, so a child that talks forever must not
/// be able to grow it. The drain is unconditional because a pipe nobody reads
/// fills up and blocks its writer: with the caller reading the child's stdout
/// to EOF, a child parked on a full stderr buffer would leave both pipes stuck
/// for good. Read errors are swallowed on purpose — whatever was captured
/// before the error is still the most useful thing to report.
#[cfg(any(target_os = "windows", test))]
fn drain_curl_stderr_with_cap<R: Read>(mut reader: R, max_bytes: usize) -> Vec<u8> {
    let mut kept = Vec::new();
    let _ = reader
        .by_ref()
        .take(max_bytes as u64)
        .read_to_end(&mut kept);
    let _ = std::io::copy(&mut reader, &mut std::io::sink());
    kept
}

pub(crate) fn https_rpc_request(
    connection: &AntigravityConnection,
    method: &str,
    body: &Value,
    timeout: Duration,
) -> Result<Value> {
    // On Windows, the reqwest (rustls) request to the local DesktopAgent
    // stalls until the timeout, while the in-box curl.exe (SChannel) completes
    // the same request instantly (#1129). The mechanism is unverified, so the
    // request is handed to curl.exe instead of guessing at a rustls-side fix.
    // `--http1.1` is a defensive pin: unlike this workspace's reqwest build
    // (no `http2` feature), curl can negotiate h2 via ALPN.
    #[cfg(target_os = "windows")]
    {
        // curl config-file values are enclosed in double quotes, inside which
        // backslashes and double quotes must be backslash-escaped.
        fn curl_config_quote(value: &str) -> String {
            let mut quoted = String::with_capacity(value.len() + 2);
            quoted.push('"');
            for ch in value.chars() {
                if matches!(ch, '\\' | '"') {
                    quoted.push('\\');
                }
                quoted.push(ch);
            }
            quoted.push('"');
            quoted
        }

        let url = format!(
            "https://127.0.0.1:{}/exa.language_server_pb.LanguageServerService/{}",
            connection.port, method
        );
        let body_str = serde_json::to_string(body)?;

        // curl.exe is invoked by absolute path so a PATH lookup cannot be
        // shadowed by a user-writable directory earlier in the search order.
        // That is the whole of what the absolute path buys. The root still
        // comes from the inherited `SystemRoot`, so a parent process that
        // controls this process' environment can still point
        // `System32\curl.exe` at a binary of its choosing, which then
        // receives the CSRF token and the RPC body on stdin. Dropping that
        // assumption means resolving the system directory through
        // `GetSystemDirectoryW`, which needs a Win32 binding this workspace
        // does not depend on; until then the environment tokscale is launched
        // with is trusted.
        let system32_curl = std::env::var_os("SystemRoot")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| std::path::PathBuf::from("C:\\Windows"))
            .join("System32\\curl.exe");

        // curl.exe stderr only ever carries a short diagnostic (`-sS` drops the
        // progress meter but keeps errors), so this is already generous.
        const MAX_CURL_STDERR_BYTES: usize = 64 * 1024;

        let max_time = format!("{:.3}", timeout.as_secs_f64().max(0.001));
        let mut cmd = std::process::Command::new(&system32_curl);
        cmd.args(windows_curl_rpc_args_with_timeout(&url, &max_time))
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        hide_windows_console(&mut cmd);
        let mut child = cmd
            .spawn()
            .with_context(|| "Failed to execute curl.exe for Windows RPC fallback")?;

        let child_stdout = child
            .stdout
            .take()
            .context("curl.exe stdout unavailable for Windows RPC fallback")?;
        let child_stderr = child
            .stderr
            .take()
            .context("curl.exe stderr unavailable for Windows RPC fallback")?;

        // stderr gets its own thread, started before anything is written to
        // stdin, and that thread reads it to EOF. Reading one pipe to EOF on
        // this thread while the child sits blocked on a full buffer in the
        // other is the classic two-pipe deadlock, so neither pipe is ever left
        // unattended: stdout is read here, stderr is read there, and both keep
        // moving no matter what the child does with the other one. Only the
        // first MAX_CURL_STDERR_BYTES are retained; the rest is discarded as
        // it arrives instead of being buffered.
        let stderr_drain = std::thread::spawn(move || {
            drain_curl_stderr_with_cap(child_stderr, MAX_CURL_STDERR_BYTES)
        });

        // The CSRF token and body ride stdin (`-K -`) rather than argv, which
        // any same-user process can read.
        let config = format!(
            "header = {}\ndata = {}\n",
            curl_config_quote(&format!("X-Codeium-Csrf-Token: {}", connection.csrf_token)),
            curl_config_quote(&body_str),
        );
        child
            .stdin
            .take()
            .context("curl.exe stdin unavailable for Windows RPC fallback")?
            .write_all(config.as_bytes())
            .context("Failed to write curl.exe config for Windows RPC fallback")?;

        // The cap is enforced while curl is still transferring, not once the
        // whole response is already in memory: at most max_rpc_body_bytes() + 1
        // bytes are ever held. Loopback is fast and `--max-time` leaves a 10s
        // window, so a DesktopAgent that streams far more than the cap would
        // otherwise be allowed to allocate all of it and only then be
        // rejected. Here it is cut off at the ceiling instead.
        let cap = max_rpc_body_bytes();
        let stdout_bytes = match read_curl_stdout_with_cap(child_stdout, cap) {
            Ok(bytes) if bytes.len() <= cap => bytes,
            outcome => {
                // Either the ceiling was blown or the pipe read failed. Both
                // end the transfer: kill curl so it stops streaming into a
                // pipe nobody is reading, reap it, and only then join the
                // drain thread, which ends as soon as the child's stderr
                // handle is gone.
                let _ = child.kill();
                let _ = child.wait();
                let _ = stderr_drain.join();
                let bytes =
                    outcome.context("Failed to read curl.exe response for Windows RPC fallback")?;
                return Err(anyhow::Error::new(RpcBodyCapError {
                    length: bytes.len(),
                    cap,
                }));
            }
        };

        let status = child
            .wait()
            .with_context(|| "Failed to execute curl.exe for Windows RPC fallback")?;
        let stderr_bytes = stderr_drain.join().unwrap_or_default();

        if !status.success() {
            anyhow::bail!(
                "Windows curl.exe RPC fallback failed (exit code {}): {}",
                status
                    .code()
                    .map(|c| c.to_string())
                    .unwrap_or_else(|| "unknown".into()),
                String::from_utf8_lossy(&stderr_bytes)
            );
        }

        let stdout = String::from_utf8_lossy(&stdout_bytes);
        let (response_body, status_line) = stdout.rsplit_once('\n').with_context(|| {
            format!("curl.exe returned no HTTP status for Antigravity RPC {method}")
        })?;
        let status: u16 = status_line.trim().parse().with_context(|| {
            format!(
                "curl.exe returned unparseable HTTP status {:?} for Antigravity RPC {method}",
                status_line.trim()
            )
        })?;
        if !(200..300).contains(&status) {
            anyhow::bail!(
                "Antigravity HTTPS RPC {} failed with status {}: {}",
                method,
                status,
                response_body
            );
        }

        serde_json::from_str(response_body).with_context(|| {
            format!("Failed to parse Antigravity RPC {method} response from curl.exe")
        })
    }

    #[cfg(not(target_os = "windows"))]
    {
        // `block_on` panics with "Cannot start a runtime from within a
        // runtime" when the calling thread already has a Tokio runtime
        // context entered (#1264): the TUI usage refresh and `tokscale
        // usage` reach this function while `has_credentials`'s own
        // current-thread runtime is mid-`block_on`, because
        // `discover_quota` reaches the IDE's language server through
        // `detect_antigravity_connections`, which is synchronous. A
        // dedicated OS thread never carries a runtime context, so the
        // nested-runtime panic is structurally impossible for every
        // caller; the scope (not `std::thread::spawn`) is what lets the
        // request keep borrowing `connection`/`method`/`body`. The
        // ~microsecond spawn cost is irrelevant next to a loopback RPC
        // with a 10s timeout, and a worker panic now degrades to `Err`
        // instead of unwinding into whatever thread called us.
        let joined: std::result::Result<Result<Value>, Box<dyn std::any::Any + Send>> =
            std::thread::scope(|scope| {
                scope
                    .spawn(|| {
                        antigravity_https_runtime()
                            .block_on(https_rpc_once(connection, method, body, timeout))
                    })
                    .join()
            });
        joined.unwrap_or_else(|_| {
            Err(anyhow::anyhow!(
                "Antigravity HTTPS RPC {method} worker thread panicked"
            ))
        })
    }
}

/// The HTTPS request future for [`https_rpc_request`], named so the spawned
/// worker above stays a one-liner: nested four levels deep, the unbreakable
/// URL literal overflowed rustfmt's max_width and forced a hanging layout
/// that reads as broken indentation.
#[cfg(not(target_os = "windows"))]
async fn https_rpc_once(
    connection: &AntigravityConnection,
    method: &str,
    body: &Value,
    timeout: Duration,
) -> Result<Value> {
    let url = format!(
        "https://127.0.0.1:{}/exa.language_server_pb.LanguageServerService/{}",
        connection.port, method
    );
    let response = antigravity_https_client()
        .post(url)
        .header("Content-Type", "application/json")
        .header("Connect-Protocol-Version", "1")
        .header("X-Codeium-Csrf-Token", &connection.csrf_token)
        .json(body)
        .timeout(timeout)
        .send()
        .await?;
    let status = response.status();
    let response_body = read_reqwest_response_with_cap(response, max_rpc_body_bytes()).await?;
    if !status.is_success() {
        anyhow::bail!(
            "Antigravity HTTPS RPC {} failed with status {}: {}",
            method,
            status,
            response_body
        );
    }
    Ok(serde_json::from_str(&response_body)?)
}

#[cfg(not(target_os = "windows"))]
fn antigravity_https_runtime() -> &'static tokio::runtime::Runtime {
    HTTPS_RPC_RUNTIME.get_or_init(|| {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("failed to create Antigravity HTTPS RPC runtime")
    })
}

#[cfg(not(target_os = "windows"))]
fn antigravity_https_client() -> &'static reqwest::Client {
    HTTPS_RPC_CLIENT.get_or_init(|| {
        tokscale_core::http::client_builder()
            // Defensive only — this is NOT what fixed any reported hang, and the
            // earlier claim that it was (#1127) was wrong. `reqwest` is built
            // `default-features = false` without `http2`, so neither it nor
            // `hyper` links `h2` at all: this client never offers h2 over ALPN
            // and has no HTTP/2 implementation to multiplex with. The pin only
            // starts meaning anything if someone enables that feature later, and
            // it stays correct if they do, because `rpc_request` issues a single
            // unary Connect POST over loopback with nothing to multiplex.
            .http1_only()
            .danger_accept_invalid_certs(true)
            .no_proxy()
            .timeout(DEFAULT_RPC_TIMEOUT)
            .build()
            .expect("failed to create Antigravity HTTPS RPC client")
    })
}

/// Reads at most `max_body_bytes` of a loopback RPC response.
///
/// `Content-Length` is consulted first so an oversized body is refused before a
/// byte of it is read, but it is never the only check: the header is optional
/// and a server is free to understate it, so the loop enforces the same ceiling
/// on what actually arrives.
///
/// Shared with the `/usage` quota provider, which reaches the same language
/// server over plain HTTP and needs the same ceiling for the same reason.
pub(crate) async fn read_reqwest_response_with_cap(
    mut response: reqwest::Response,
    max_body_bytes: usize,
) -> Result<String> {
    if let Some(length) = response.content_length() {
        if length > max_body_bytes as u64 {
            return Err(anyhow::Error::new(RpcBodyCapError {
                length: length as usize,
                cap: max_body_bytes,
            }));
        }
    }

    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        if body.len().saturating_add(chunk.len()) > max_body_bytes {
            return Err(anyhow::Error::new(RpcBodyCapError {
                length: body.len().saturating_add(chunk.len()),
                cap: max_body_bytes,
            }));
        }
        body.extend_from_slice(&chunk);
    }

    Ok(String::from_utf8(body)?)
}

fn rpc_request_plain_http(
    connection: &AntigravityConnection,
    method: &str,
    body: &Value,
    timeout: Duration,
) -> Result<Value> {
    let address = std::net::SocketAddr::from(([127, 0, 0, 1], connection.port));
    let mut stream = TcpStream::connect_timeout(&address, timeout).with_context(|| {
        format!(
            "Failed to connect to Antigravity RPC on port {}",
            connection.port
        )
    })?;

    stream.set_read_timeout(Some(timeout))?;
    stream.set_write_timeout(Some(timeout.min(Duration::from_secs(5))))?;

    let body_text = serde_json::to_string(body)?;
    let request = format!(
        "POST /exa.language_server_pb.LanguageServerService/{} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnect-Protocol-Version: 1\r\nX-Codeium-Csrf-Token: {}\r\nConnection: close\r\n\r\n{}",
        method,
        connection.port,
        body_text.len(),
        connection.csrf_token,
        body_text
    );

    stream.write_all(request.as_bytes())?;

    let mut reader = BufReader::new(stream);
    let mut status_line = String::new();
    reader.read_line(&mut status_line)?;

    let status_code = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|value| value.parse::<u16>().ok())
        .ok_or_else(|| anyhow::anyhow!("Malformed HTTP response from Antigravity RPC"))?;

    let mut content_length: Option<usize> = None;
    let mut chunked = false;
    loop {
        let mut header = String::new();
        reader.read_line(&mut header)?;
        let trimmed = header.trim();
        if trimmed.is_empty() {
            break;
        }

        let lower = trimmed.to_ascii_lowercase();
        if let Some(value) = lower.strip_prefix("content-length:") {
            content_length = value.trim().parse::<usize>().ok();
        }
        if lower.contains("transfer-encoding") && lower.contains("chunked") {
            chunked = true;
        }
    }

    let cap = max_rpc_body_bytes();
    let response_body = if chunked {
        read_chunked_body(&mut reader)?
    } else if let Some(length) = content_length {
        if length > cap {
            return Err(anyhow::Error::new(RpcBodyCapError { length, cap }));
        }
        let mut bytes = vec![0_u8; length];
        reader.read_exact(&mut bytes)?;
        String::from_utf8(bytes)?
    } else {
        let mut text = String::new();
        reader
            .by_ref()
            .take(cap as u64 + 1)
            .read_to_string(&mut text)?;
        if text.len() > cap {
            return Err(anyhow::Error::new(RpcBodyCapError {
                length: text.len(),
                cap,
            }));
        }
        text
    };

    if status_code != 200 {
        // A completed HTTP response proves the transport. In particular, a
        // missing historical trajectory's 404 must not trigger a TLS retry.
        if (400..500).contains(&status_code) {
            return Ok(Value::Null);
        }
        return Err(anyhow::anyhow!(
            "Antigravity RPC {} failed with status {}: {}",
            method,
            status_code,
            response_body
        ));
    }

    Ok(serde_json::from_str(&response_body)?)
}

fn read_chunked_body(reader: &mut BufReader<TcpStream>) -> Result<String> {
    read_chunked_body_with_cap(reader, max_rpc_body_bytes())
}

fn read_chunked_body_prefix(
    reader: &mut BufReader<TcpStream>,
    max_body_bytes: usize,
) -> Result<String> {
    let mut body = Vec::new();
    while body.len() < max_body_bytes {
        let mut size_line = String::new();
        reader.read_line(&mut size_line)?;
        let chunk_size = parse_chunk_size_line(&size_line)?;
        if chunk_size == 0 {
            break;
        }

        let remaining = max_body_bytes - body.len();
        let read_size = chunk_size.min(remaining);
        let mut chunk = vec![0_u8; read_size];
        reader.read_exact(&mut chunk)?;
        body.extend_from_slice(&chunk);

        if read_size < chunk_size {
            break;
        }

        let mut crlf = [0_u8; 2];
        reader.read_exact(&mut crlf)?;
    }

    Ok(String::from_utf8(body)?)
}

fn read_chunked_body_with_cap(
    reader: &mut BufReader<TcpStream>,
    max_body_bytes: usize,
) -> Result<String> {
    let mut body = Vec::new();
    loop {
        let mut size_line = String::new();
        reader.read_line(&mut size_line)?;
        let chunk_size = parse_chunk_size_line(&size_line)?;
        if chunk_size == 0 {
            break;
        }

        if chunk_size > max_body_bytes || body.len().saturating_add(chunk_size) > max_body_bytes {
            return Err(anyhow::Error::new(RpcBodyCapError {
                length: body.len().saturating_add(chunk_size),
                cap: max_body_bytes,
            }));
        }

        let mut chunk = vec![0_u8; chunk_size];
        reader.read_exact(&mut chunk)?;
        body.extend_from_slice(&chunk);

        let mut crlf = [0_u8; 2];
        reader.read_exact(&mut crlf)?;
    }

    Ok(String::from_utf8(body)?)
}

fn parse_chunk_size_line(size_line: &str) -> Result<usize> {
    let trimmed = size_line.trim();
    let chunk_size = trimmed
        .split(';')
        .next()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| anyhow::anyhow!("Missing chunk size"))?;

    usize::from_str_radix(chunk_size, 16)
        .with_context(|| format!("Invalid chunk size line: {trimmed}"))
}

fn normalize_trajectory_summaries(response: &Value, fingerprint: &str) -> Vec<TrajectorySummary> {
    let items: Vec<Value> = if let Some(array) = response
        .get("trajectorySummaries")
        .and_then(Value::as_array)
    {
        array.to_vec()
    } else if let Some(object) = response
        .get("trajectorySummaries")
        .and_then(Value::as_object)
    {
        object
            .iter()
            .map(|(key, value)| {
                let mut entry = value.clone();
                if entry.get("cascadeId").is_none() {
                    entry["cascadeId"] = Value::String(key.clone());
                }
                entry
            })
            .collect()
    } else if let Some(array) = response
        .get("cascadeTrajectories")
        .and_then(Value::as_array)
    {
        array.to_vec()
    } else {
        Vec::new()
    };

    items
        .into_iter()
        .filter_map(|item| normalize_trajectory_summary(&item, fingerprint))
        .collect()
}

fn fetch_session_artifact(
    summary: &TrajectorySummary,
    connections: &[AntigravityConnection],
    budget: &mut TrajectoryEnrichmentBudget,
    deadline: Option<&SyncDeadline>,
) -> Result<Option<SessionArtifact>> {
    let preferred = connections
        .iter()
        .find(|connection| connection.fingerprint == summary.connection_fingerprint);

    let mut ordered: Vec<&AntigravityConnection> = Vec::new();
    if let Some(preferred_connection) = preferred {
        ordered.push(preferred_connection);
    }
    ordered.extend(
        connections
            .iter()
            .filter(|connection| connection.fingerprint != summary.connection_fingerprint),
    );

    let mut last_error: Option<anyhow::Error> = None;
    for connection in ordered {
        match try_fetch_session_artifact(summary, connection, budget, deadline) {
            Ok(Some(artifact)) => return Ok(Some(artifact)),
            Ok(None) => {}
            Err(err) => last_error = Some(err),
        }
    }

    if let Some(err) = last_error {
        return Err(err);
    }
    Ok(None)
}

/// Budget and per-connection circuit breaker for the OPTIONAL
/// `GetCascadeTrajectory` enrichment.
///
/// `sync` holds its exclusive cache lock while it walks every session, and each
/// session whose metadata carries usage without timestamps costs one extra
/// synchronous RPC. That call is best-effort: when it fails the session simply
/// keeps its metadata-derived timestamp, which is what
/// [`try_fetch_session_artifact`] has always done per session. But "fails"
/// means the full 10s transport timeout when the endpoint stalls rather than
/// refuses, and only after that timeout is the error discarded. With metadata
/// still answering, a few hundred affected sessions therefore turn a sync into
/// tens of minutes while the held lock blocks every other sync and purge.
///
/// Two limits bound that, and both only ever count *wasted* time. A healthy
/// enrichment over loopback finishes in milliseconds and is never charged, so a
/// large well-behaved history keeps all of its timestamps no matter how many
/// sessions it has — degrading enrichment must never be the normal outcome, and
/// must never fail the sync.
///
/// - Per connection, [`TRAJECTORY_ENRICHMENT_FAILURE_THRESHOLD`] consecutive
///   failures write that connection off for the remainder of the sync. One
///   failure is indistinguishable from a session whose trajectory genuinely is
///   not available, so tripping on the first would give up enrichment for an
///   entire history because of one bad session. Two in a row on the same
///   connection means the endpoint is the problem, not the session; the extra
///   attempt costs at most one more transport timeout per connection.
/// - Across the whole sync, [`TRAJECTORY_ENRICHMENT_BUDGET`] of accumulated
///   failure time stops enrichment outright. At the 10s transport timeout that
///   is six stalled requests for the entire run, so the worst case this
///   optional work can add to a sync is about a minute regardless of how many
///   sessions or connections are involved. It is the backstop for what the
///   per-connection breaker cannot bound on its own: many connections, or one
///   that alternates between answering and stalling so its consecutive-failure
///   count keeps resetting.
#[derive(Debug)]
struct TrajectoryEnrichmentBudget {
    budget: Duration,
    failure_threshold: u32,
    wasted: Duration,
    consecutive_failures: HashMap<String, u32>,
    metadata_consecutive_failures: HashMap<String, u32>,
}

impl TrajectoryEnrichmentBudget {
    fn new() -> Self {
        Self::with_limits(
            TRAJECTORY_ENRICHMENT_BUDGET,
            TRAJECTORY_ENRICHMENT_FAILURE_THRESHOLD,
        )
    }

    /// Split out so the budget decision is exercisable without spending real
    /// wall clock on stalled sockets.
    fn with_limits(budget: Duration, failure_threshold: u32) -> Self {
        Self {
            budget,
            failure_threshold,
            wasted: Duration::ZERO,
            consecutive_failures: HashMap::new(),
            metadata_consecutive_failures: HashMap::new(),
        }
    }

    fn should_attempt(&self, fingerprint: &str) -> bool {
        if self.wasted >= self.budget {
            return false;
        }
        self.consecutive_failures
            .get(fingerprint)
            .copied()
            .unwrap_or(0)
            < self.failure_threshold
    }

    /// A connection that answers is given its full allowance back: a single
    /// blip must not accumulate across an otherwise healthy sync.
    fn record_success(&mut self, fingerprint: &str) {
        self.consecutive_failures.remove(fingerprint);
    }

    fn record_failure(&mut self, fingerprint: &str, elapsed: Duration) {
        self.wasted = self.wasted.saturating_add(elapsed);
        *self
            .consecutive_failures
            .entry(fingerprint.to_string())
            .or_insert(0) += 1;
    }

    /// Record wasted time for a failure specific to a single session (such as exceeding
    /// the RPC body cap) without incrementing the connection's consecutive failure count,
    /// so an oversized session does not trip the connection circuit breaker for other sessions.
    fn record_session_failure(&mut self, elapsed: Duration) {
        self.wasted = self.wasted.saturating_add(elapsed);
    }

    fn metadata_should_attempt(&self, fingerprint: &str) -> bool {
        if self.wasted >= self.budget {
            return false;
        }
        self.metadata_consecutive_failures
            .get(fingerprint)
            .copied()
            .unwrap_or(0)
            < self.failure_threshold
    }

    fn record_metadata_failure(&mut self, fingerprint: &str, elapsed: Duration) {
        self.wasted = self.wasted.saturating_add(elapsed);
        *self
            .metadata_consecutive_failures
            .entry(fingerprint.to_string())
            .or_insert(0) += 1;
    }

    fn record_metadata_success(&mut self, fingerprint: &str) {
        self.metadata_consecutive_failures.remove(fingerprint);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RpcBodyCapError {
    pub length: usize,
    pub cap: usize,
}

impl std::fmt::Display for RpcBodyCapError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Antigravity RPC body of {} bytes exceeds {} cap",
            self.length, self.cap
        )
    }
}

impl std::error::Error for RpcBodyCapError {}

fn is_rpc_cap_error(err: &anyhow::Error) -> bool {
    err.chain()
        .any(|cause| cause.downcast_ref::<RpcBodyCapError>().is_some())
}

/// Best-effort timestamps for sessions whose metadata does not carry its own.
///
/// Every failure mode logs a warning and returns Err so the caller can decide
/// whether to preserve existing valid cached data or fall back to metadata timestamps.
fn fetch_usage_timestamps(
    summary: &TrajectorySummary,
    connection: &AntigravityConnection,
    budget: &mut TrajectoryEnrichmentBudget,
    deadline: Option<&SyncDeadline>,
) -> Result<HashMap<String, i64>> {
    if !budget.should_attempt(&connection.fingerprint) {
        let err = anyhow::anyhow!(
            "trajectory enrichment budget exhausted or circuit breaker open for connection {}",
            connection.fingerprint
        );
        return Err(err);
    }

    let started = Instant::now();
    match rpc_request_with_deadline(
        connection,
        "GetCascadeTrajectory",
        &serde_json::json!({ "cascadeId": summary.session_id }),
        deadline,
    ) {
        Ok(trajectory) => {
            budget.record_success(&connection.fingerprint);
            Ok(usage_timestamps_from_trajectory(&trajectory))
        }
        Err(err) => {
            eprintln!(
                "Warning: failed to fetch Antigravity trajectory timestamps for session {}: {err:#}",
                summary.session_id
            );
            let is_cap_error = is_rpc_cap_error(&err);
            if is_cap_error {
                budget.record_session_failure(started.elapsed());
            } else {
                budget.record_failure(&connection.fingerprint, started.elapsed());
            }
            Err(err)
        }
    }
}

fn try_fetch_session_artifact(
    summary: &TrajectorySummary,
    connection: &AntigravityConnection,
    budget: &mut TrajectoryEnrichmentBudget,
    deadline: Option<&SyncDeadline>,
) -> Result<Option<SessionArtifact>> {
    if !budget.metadata_should_attempt(&connection.fingerprint) {
        let err = anyhow::anyhow!(
            "Antigravity metadata budget exhausted or circuit breaker open for connection {}",
            connection.fingerprint
        );
        return Err(err);
    }

    let metadata_started = Instant::now();
    let response = match rpc_request_with_deadline(
        connection,
        "GetCascadeTrajectoryGeneratorMetadata",
        &serde_json::json!({ "cascadeId": summary.session_id }),
        deadline,
    ) {
        Ok(value) => {
            budget.record_metadata_success(&connection.fingerprint);
            value
        }
        Err(err) => {
            budget.record_metadata_failure(&connection.fingerprint, metadata_started.elapsed());
            eprintln!(
                "Warning: failed to fetch Antigravity metadata for session {}: {err:#}",
                summary.session_id
            );
            return Err(err);
        }
    };

    let metadata = response
        .get("generatorMetadata")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if metadata.is_empty() {
        return Ok(None);
    }

    let usage_timestamps = if session_metadata_needs_trajectory_timestamps(&metadata) {
        match fetch_usage_timestamps(summary, connection, budget, deadline) {
            Ok(timestamps) => timestamps,
            Err(err) => {
                let cached = cached_usage_timestamps(&summary.session_id);
                if !cached.is_empty() {
                    eprintln!(
                        "Warning: failed to enrich Antigravity timestamps for session {}: {err:#}; reusing timestamps from the cached session artifact",
                        summary.session_id
                    );
                } else if cached_artifact_has_timestamps(&summary.session_id) {
                    // Timestamped usage lines that carry neither a responseId
                    // nor a messageId: artifacts written before messageId was
                    // recorded, or usage with no identity at all. Nothing can
                    // be matched back, so say so instead of resetting quietly.
                    eprintln!(
                        "Warning: failed to enrich Antigravity timestamps for session {}: {err:#}; the cached session artifact has timestamps but none carry a responseId or messageId to reuse, so timestamps come from the current metadata only",
                        summary.session_id
                    );
                }
                cached
            }
        }
    } else {
        HashMap::new()
    };
    let lines = normalize_session_metadata_with_timestamps(
        &summary.session_id,
        &metadata,
        &usage_timestamps,
    )?;
    if lines.is_empty() {
        return Ok(None);
    }

    let contents = format!("{}\n", lines.join("\n"));
    let artifact_hash = {
        use sha2::{Digest, Sha256};
        let mut hasher = Sha256::new();
        hasher.update(contents.as_bytes());
        Some(format!("sha256:{:x}", hasher.finalize()))
    };

    Ok(Some(SessionArtifact {
        contents,
        last_modified_ms: summary.last_modified_ms,
        step_count: summary.step_count,
        artifact_hash,
    }))
}

fn session_metadata_needs_trajectory_timestamps(metadata: &[Value]) -> bool {
    metadata.iter().any(|meta| {
        let chat_model = meta.get("chatModel").unwrap_or(meta);
        let chat_created_at = chat_model
            .get("chatStartMetadata")
            .and_then(|value| value.get("createdAt"))
            .and_then(parse_timestamp_value);

        chat_model
            .get("retryInfos")
            .and_then(Value::as_array)
            .map(|retry_infos| {
                retry_infos.iter().any(|retry| {
                    let usage = retry.get("usage").unwrap_or(retry);
                    let has_usage = to_safe_i64(usage.get("inputTokens")) > 0
                        || to_safe_i64(usage.get("outputTokens")) > 0
                        || to_safe_i64(usage.get("responseOutputTokens")) > 0
                        || to_safe_i64(usage.get("cacheReadTokens")) > 0
                        || to_safe_i64(usage.get("cacheWriteTokens")) > 0
                        || to_safe_i64(usage.get("thinkingOutputTokens")) > 0;
                    let has_timestamp = usage
                        .get("createdAt")
                        .or_else(|| usage.get("timestamp"))
                        .and_then(parse_timestamp_value)
                        .or(chat_created_at)
                        .is_some();
                    has_usage && !has_timestamp
                })
            })
            .unwrap_or(false)
    })
}

fn usage_timestamp_key(prefix: &str, value: Option<&Value>) -> Option<String> {
    value
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .map(|value| format!("{prefix}:{value}"))
}

fn insert_usage_timestamp(timestamps: &mut HashMap<String, i64>, usage: &Value, timestamp: i64) {
    for key in [
        usage_timestamp_key("response", usage.get("responseId")),
        usage_timestamp_key("message", usage.get("messageId")),
    ]
    .into_iter()
    .flatten()
    {
        timestamps
            .entry(key)
            .and_modify(|current| *current = (*current).min(timestamp))
            .or_insert(timestamp);
    }
}

fn usage_timestamps_from_trajectory(response: &Value) -> HashMap<String, i64> {
    let mut timestamps = HashMap::new();
    let trajectory = response.get("trajectory").unwrap_or(response);
    let Some(steps) = trajectory.get("steps").and_then(Value::as_array) else {
        return timestamps;
    };

    for step in steps {
        let Some(metadata) = step.get("metadata") else {
            continue;
        };
        let Some(usage) = metadata.get("modelUsage") else {
            continue;
        };
        let timestamp = [
            "createdAt",
            "startedAt",
            "completedAt",
            "finishedGeneratingAt",
            "viewableAt",
        ]
        .iter()
        .find_map(|field| metadata.get(*field).and_then(parse_timestamp_value));
        if let Some(timestamp) = timestamp {
            insert_usage_timestamp(&mut timestamps, usage, timestamp);
        }
    }

    timestamps
}

fn timestamp_for_usage(usage: &Value, timestamps: &HashMap<String, i64>) -> Option<i64> {
    [
        usage_timestamp_key("response", usage.get("responseId")),
        usage_timestamp_key("message", usage.get("messageId")),
    ]
    .into_iter()
    .flatten()
    .find_map(|key| timestamps.get(&key).copied())
}

#[cfg(test)]
fn normalize_session_metadata(session_id: &str, metadata: &[Value]) -> Result<Vec<String>> {
    normalize_session_metadata_with_timestamps(session_id, metadata, &HashMap::new())
}

fn normalize_session_metadata_with_timestamps(
    session_id: &str,
    metadata: &[Value],
    usage_timestamps: &HashMap<String, i64>,
) -> Result<Vec<String>> {
    let mut lines = Vec::new();

    for meta in metadata {
        let chat_model = meta.get("chatModel").unwrap_or(meta);
        let model_id = resolve_model_id(chat_model);
        let created_at = chat_model
            .get("chatStartMetadata")
            .and_then(|value| value.get("createdAt"))
            .and_then(parse_timestamp_value);

        lines.push(serde_json::to_string(&serde_json::json!({
            "type": "session_meta",
            "sessionId": session_id,
            "modelId": model_id,
            "timestamp": created_at,
            "version": 2,
        }))?);

        if let Some(retry_infos) = chat_model.get("retryInfos").and_then(Value::as_array) {
            for retry in retry_infos {
                let usage = retry.get("usage").unwrap_or(retry);
                let input = to_safe_i64(usage.get("inputTokens"));
                let cache_read = to_safe_i64(usage.get("cacheReadTokens"));
                let cache_write = to_safe_i64(usage.get("cacheWriteTokens"));
                let reasoning = to_safe_i64(usage.get("thinkingOutputTokens"));
                let output =
                    parse_safe_i64(usage.get("responseOutputTokens")).unwrap_or_else(|| {
                        to_safe_i64(usage.get("outputTokens"))
                            .saturating_sub(reasoning)
                            .max(0)
                    });
                let timestamp = usage
                    .get("createdAt")
                    .or_else(|| usage.get("timestamp"))
                    .and_then(parse_timestamp_value)
                    .or_else(|| timestamp_for_usage(usage, usage_timestamps))
                    .or(created_at);

                if input == 0
                    && output == 0
                    && cache_read == 0
                    && cache_write == 0
                    && reasoning == 0
                {
                    continue;
                }

                // Both identities go into the artifact so that
                // `cached_usage_timestamps` can key a recovered timestamp the
                // same way trajectory enrichment did. Usage that metadata
                // identifies only by messageId is enriched through the
                // trajectory's `message:<id>` key; with only responseId on
                // disk, that timestamp could never be matched back.
                lines.push(serde_json::to_string(&serde_json::json!({
                    "type": "usage",
                    "sessionId": session_id,
                    "modelId": model_id,
                    "timestamp": timestamp,
                    "input": input,
                    "output": output,
                    "cacheRead": cache_read,
                    "cacheWrite": cache_write,
                    "reasoning": reasoning,
                    "responseId": usage.get("responseId").and_then(Value::as_str),
                    "messageId": usage.get("messageId").and_then(Value::as_str),
                    "v": 2,
                }))?);
            }
        }
    }

    Ok(lines)
}

fn resolve_model_id(chat_model: &Value) -> String {
    chat_model
        .get("responseModel")
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .or_else(|| {
            chat_model
                .get("model")
                .and_then(Value::as_str)
                .filter(|value| !value.trim().is_empty())
        })
        .unwrap_or("unknown")
        .to_string()
}

/// A token counter clamped to zero, or `None` when the field is absent or
/// is not a number.
fn parse_safe_i64(value: Option<&Value>) -> Option<i64> {
    let inner = value?;
    inner
        .as_i64()
        .or_else(|| inner.as_u64().and_then(|number| i64::try_from(number).ok()))
        .or_else(|| inner.as_str().and_then(|text| text.parse::<i64>().ok()))
        .map(|number| number.max(0))
}

fn to_safe_i64(value: Option<&Value>) -> i64 {
    parse_safe_i64(value).unwrap_or(0)
}

fn stale_relative_paths(previous: &AntigravityManifest, next: &AntigravityManifest) -> Vec<String> {
    // Key both sides the way `delete_artifact_relative_path` resolves them.
    // `to_relative_artifact_path` renders with the native separator, so the
    // same artifact reads `sessions\<id>.jsonl` in a manifest written on
    // Windows and `sessions/<id>.jsonl` in one written on Unix. Comparing the
    // raw strings would retire the old spelling while deletion normalises it
    // back onto the file the new manifest still points at.
    let next_paths: std::collections::HashSet<String> = next
        .sessions
        .iter()
        .map(|session| normalize_artifact_path_separators(&session.artifact_path))
        .collect();

    previous
        .sessions
        .iter()
        .filter(|session| {
            !next_paths.contains(&normalize_artifact_path_separators(&session.artifact_path))
        })
        .map(|session| session.artifact_path.clone())
        .collect()
}

fn cleanup_stale_session_artifacts(
    previous: &AntigravityManifest,
    next: &AntigravityManifest,
) -> Result<()> {
    // Second gate, on the resolved path rather than the text. Cleanup runs
    // after `save_antigravity_manifest`, so a deletion here is unrecoverable
    // and unannounced: the manifest already advertises the artifact. Any future
    // spelling that `stale_relative_paths` fails to equate but resolution does
    // stops here instead of destroying live data.
    let live: std::collections::HashSet<PathBuf> = next
        .sessions
        .iter()
        .filter_map(|session| resolve_cache_relative_artifact_path(&session.artifact_path).ok())
        .collect();

    for relative_path in stale_relative_paths(previous, next) {
        let resolved = resolve_cache_relative_artifact_path(&relative_path)?;
        if live.contains(&resolved) {
            continue;
        }
        delete_artifact_relative_path(&relative_path)?;
    }

    Ok(())
}

fn parse_timestamp_value(value: &Value) -> Option<i64> {
    value
        .as_i64()
        .or_else(|| value.as_u64().and_then(|number| i64::try_from(number).ok()))
        .or_else(|| {
            value.as_str().and_then(|text| {
                text.parse::<i64>().ok().or_else(|| {
                    chrono::DateTime::parse_from_rfc3339(text)
                        .ok()
                        .map(|datetime| datetime.timestamp_millis())
                })
            })
        })
        .filter(|timestamp| *timestamp > 0)
}

fn normalize_trajectory_summary(item: &Value, fingerprint: &str) -> Option<TrajectorySummary> {
    let session_id = first_string(&[
        item.get("cascadeId"),
        item.get("trajectoryId"),
        item.get("id"),
        item.get("sessionId"),
    ])?;

    Some(TrajectorySummary {
        session_id,
        last_modified_ms: parse_timestamp(&[
            item.get("lastModifiedTime"),
            item.get("lastModified"),
            item.get("updatedAt"),
            item.get("modifiedAt"),
        ]),
        step_count: first_i32(&[
            item.get("stepCount"),
            item.get("numSteps"),
            item.get("totalSteps"),
        ]),
        connection_fingerprint: fingerprint.to_string(),
    })
}

fn is_better_summary(next: &TrajectorySummary, current: &TrajectorySummary) -> bool {
    let next_modified = next.last_modified_ms.unwrap_or_default();
    let current_modified = current.last_modified_ms.unwrap_or_default();
    if next_modified != current_modified {
        return next_modified > current_modified;
    }

    next.step_count.unwrap_or_default() > current.step_count.unwrap_or_default()
}

fn first_string(values: &[Option<&Value>]) -> Option<String> {
    values.iter().find_map(|value| {
        value
            .and_then(|inner| inner.as_str())
            .filter(|text| !text.trim().is_empty())
            .map(|text| text.to_string())
    })
}

fn first_i32(values: &[Option<&Value>]) -> Option<i32> {
    values.iter().find_map(|value| {
        value.and_then(|inner| {
            inner
                .as_i64()
                .and_then(|number| i32::try_from(number).ok())
                .or_else(|| inner.as_u64().and_then(|number| i32::try_from(number).ok()))
                .or_else(|| inner.as_str().and_then(|text| text.parse::<i32>().ok()))
        })
    })
}

fn parse_timestamp(values: &[Option<&Value>]) -> Option<i64> {
    values.iter().find_map(|value| {
        value.and_then(|inner| {
            inner
                .as_i64()
                .or_else(|| inner.as_u64().and_then(|number| i64::try_from(number).ok()))
                .or_else(|| {
                    inner
                        .as_str()
                        .and_then(|text| chrono::DateTime::parse_from_rfc3339(text).ok())
                        .map(|datetime| datetime.timestamp_millis())
                })
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serial_test::serial;
    use std::ffi::OsString;

    /// RAII guard that redirects every tokscale config-dir lookup into a
    /// caller-supplied directory and restores the previous environment on
    /// drop (including on panic). Setting `HOME` alone is not sufficient on
    /// Linux CI runners because `dirs::config_dir()` honors
    /// `$XDG_CONFIG_HOME` first; tokscale's own `paths::get_config_dir()`
    /// short-circuits on `TOKSCALE_CONFIG_DIR`, which is the canonical
    /// hermetic override for tests.
    struct TestEnvGuard {
        prev_home: Option<OsString>,
        prev_config_dir: Option<OsString>,
    }

    impl TestEnvGuard {
        fn redirect_to(path: &Path) -> Self {
            let prev_home = std::env::var_os("HOME");
            let prev_config_dir = std::env::var_os("TOKSCALE_CONFIG_DIR");
            std::env::set_var("HOME", path);
            std::env::set_var("TOKSCALE_CONFIG_DIR", path);
            Self {
                prev_home,
                prev_config_dir,
            }
        }
    }

    impl Drop for TestEnvGuard {
        fn drop(&mut self) {
            match self.prev_home.take() {
                Some(home) => std::env::set_var("HOME", home),
                None => std::env::remove_var("HOME"),
            }
            match self.prev_config_dir.take() {
                Some(dir) => std::env::set_var("TOKSCALE_CONFIG_DIR", dir),
                None => std::env::remove_var("TOKSCALE_CONFIG_DIR"),
            }
        }
    }

    /// Panic-safe environment variable guard that captures the prior value
    /// and restores it on drop.
    struct EnvVarGuard {
        key: &'static str,
        prev: Option<OsString>,
    }

    impl EnvVarGuard {
        fn set(key: &'static str, value: &str) -> Self {
            let prev = std::env::var_os(key);
            std::env::set_var(key, value);
            Self { key, prev }
        }

        fn remove(key: &'static str) -> Self {
            let prev = std::env::var_os(key);
            std::env::remove_var(key);
            Self { key, prev }
        }
    }

    impl Drop for EnvVarGuard {
        fn drop(&mut self) {
            match self.prev.take() {
                Some(val) => std::env::set_var(self.key, val),
                None => std::env::remove_var(self.key),
            }
        }
    }

    fn sample_manifest() -> AntigravityManifest {
        AntigravityManifest {
            version: ANTIGRAVITY_MANIFEST_VERSION,
            synced_at: Some("2026-03-24T00:00:00Z".to_string()),
            connections: vec![ManifestConnectionEntry {
                fingerprint: "pid:1:port:1234".to_string(),
                pid: 1,
                port: 1234,
            }],
            sessions: vec![ManifestSessionEntry {
                session_id: "session-1".to_string(),
                artifact_path: "sessions/session-1.jsonl".to_string(),
                last_modified_ms: Some(100),
                step_count: Some(2),
                connection_fingerprint: "pid:1:port:1234".to_string(),
                artifact_hash: Some("sha256:abc".to_string()),
            }],
        }
    }

    #[test]
    fn local_conversation_databases_count_only_db_files() {
        let home = tempfile::tempdir().unwrap();
        assert_eq!(
            local_conversation_databases_in(home.path(), false),
            LocalConversationDatabases::default()
        );

        let stable = home.path().join(".gemini/antigravity/conversations");
        let insiders = home
            .path()
            .join(".gemini/antigravity-insiders/conversations");
        let cli = home.path().join(".gemini/antigravity-cli/conversations");
        for dir in [&stable, &insiders, &cli] {
            fs::create_dir_all(dir).unwrap();
        }
        for name in ["a.db", "a.db-wal", "a.db-shm", "old.pb"] {
            fs::write(stable.join(name), b"x").unwrap();
        }
        fs::write(insiders.join("b.db"), b"x").unwrap();
        fs::write(insiders.join("c.db"), b"x").unwrap();
        fs::write(cli.join("d.db"), b"x").unwrap();

        let local = local_conversation_databases_in(home.path(), false);
        assert_eq!(local.total(), 4);
        // Dirs are reported in path-sorted order (`PathBuf` component order).
        assert_eq!(
            local.dirs,
            vec![
                LocalConversationDir {
                    path: stable,
                    count: 1,
                },
                LocalConversationDir {
                    path: cli,
                    count: 1
                },
                LocalConversationDir {
                    path: insiders,
                    count: 2,
                },
            ]
        );
    }

    #[test]
    #[serial]
    fn local_conversation_databases_respect_gemini_cli_home() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("home");
        let env_gemini_home = temp.path().join("env-gemini");
        let _guard = EnvVarGuard::set(
            "GEMINI_CLI_HOME",
            env_gemini_home.to_str().expect("temp paths are utf-8"),
        );

        let default_db = home.join(".gemini/antigravity/conversations/default.db");
        let env_db = env_gemini_home.join("antigravity/conversations/env.db");
        let env_cli_db = env_gemini_home.join("antigravity-cli/conversations/cli.db");
        for db in [&default_db, &env_db, &env_cli_db] {
            fs::create_dir_all(db.parent().unwrap()).unwrap();
            fs::write(db, b"x").unwrap();
        }

        let with_env = local_conversation_databases_in(&home, true);
        assert_eq!(with_env.total(), 3);
        assert!(with_env
            .dirs
            .iter()
            .any(|dir| dir.path == default_db.parent().unwrap()));
        assert!(with_env
            .dirs
            .iter()
            .any(|dir| dir.path == env_db.parent().unwrap()));
        assert!(with_env
            .dirs
            .iter()
            .any(|dir| dir.path == env_cli_db.parent().unwrap()));

        let without_env = local_conversation_databases_in(&home, false);
        assert_eq!(without_env.total(), 1);
        assert_eq!(
            without_env.dirs[0].path,
            default_db.parent().unwrap(),
            "explicit-home scans must ignore GEMINI_CLI_HOME"
        );
    }

    #[test]
    #[serial]
    #[cfg(unix)]
    fn local_conversation_databases_dedupes_canonical_gemini_homes() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("home");
        let default_gemini_home = home.join(".gemini");
        let db = default_gemini_home.join("antigravity/conversations/a.db");
        fs::create_dir_all(db.parent().unwrap()).unwrap();
        fs::write(db, b"x").unwrap();

        let env_alias = temp.path().join("env-gemini-alias");
        std::os::unix::fs::symlink(&default_gemini_home, &env_alias).unwrap();
        let _guard = EnvVarGuard::set(
            "GEMINI_CLI_HOME",
            env_alias.to_str().expect("temp paths are utf-8"),
        );

        let local = local_conversation_databases_in(&home, true);
        assert_eq!(local.total(), 1);
        assert_eq!(local.dirs.len(), 1);
    }

    #[test]
    fn status_json_includes_local_conversation_database_inventory() {
        let local_dir = LocalConversationDir {
            path: PathBuf::from("gemini-home")
                .join("antigravity")
                .join("conversations"),
            count: 2,
        };
        let local_path = local_dir.path.to_string_lossy().into_owned();
        let status = AntigravityStatus {
            cache_dir: "cache".to_string(),
            manifest_path: "cache/manifest.json".to_string(),
            cache_exists: true,
            sessions_dir_exists: true,
            manifest_exists: true,
            detected_connections: 0,
            local_conversation_databases: 2,
            local_conversation_dirs: vec![local_dir],
            cached_sessions: 0,
            last_synced_at: None,
        };

        let json = serde_json::to_value(&status).unwrap();
        assert_eq!(json["localConversationDatabases"], serde_json::json!(2));
        assert_eq!(
            json["localConversationDirs"][0]["path"],
            serde_json::json!(local_path)
        );
        assert_eq!(
            json["localConversationDirs"][0]["count"],
            serde_json::json!(2)
        );
    }

    #[test]
    #[serial]
    fn local_conversation_databases_env_replaces_cli_root_like_the_scanner() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("home");
        let env_home = temp.path().join("env-gemini");

        let default_stale_cli = home.join(".gemini/antigravity-cli/conversations/stale.db");
        let default_ext = home.join(".gemini/antigravity/conversations/ext.db");
        let default_insiders = home.join(".gemini/antigravity-insiders/conversations/ins.db");
        let env_ext = env_home.join("antigravity/conversations/env-ext.db");
        let env_insiders = env_home.join("antigravity-insiders/conversations/env-ins.db");
        let env_cli = env_home.join("antigravity-cli/conversations/env-cli.db");
        for db in [
            &default_stale_cli,
            &default_ext,
            &default_insiders,
            &env_ext,
            &env_insiders,
            &env_cli,
        ] {
            fs::create_dir_all(db.parent().unwrap()).unwrap();
            fs::write(db, b"x").unwrap();
        }
        let _guard = EnvVarGuard::set(
            "GEMINI_CLI_HOME",
            env_home.to_str().expect("temp paths are utf-8"),
        );

        let local = local_conversation_databases_in(&home, true);
        let paths: Vec<PathBuf> = local.dirs.iter().map(|dir| dir.path.clone()).collect();
        // `GEMINI_CLI_HOME` replaces the default home for the CLI client exactly
        // like `PathRoot::EnvVar` does in the scanner: the stale default
        // `antigravity-cli` root must not be reported as scanned.
        assert!(
            !paths.contains(&default_stale_cli.parent().unwrap().to_path_buf()),
            "stale default antigravity-cli root must not be reported: {paths:?}"
        );
        assert_eq!(paths.len(), 5, "unexpected roots: {paths:?}");
        for expected in [
            default_ext.parent().unwrap(),
            default_insiders.parent().unwrap(),
            env_ext.parent().unwrap(),
            env_insiders.parent().unwrap(),
            env_cli.parent().unwrap(),
        ] {
            assert!(
                paths.contains(&expected.to_path_buf()),
                "missing scanner root {expected:?} in {paths:?}"
            );
        }
        assert_eq!(local.total(), 5);
    }

    #[cfg(unix)]
    #[test]
    fn local_conversation_databases_counts_files_shared_across_roots_once() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path();
        let stable_db = home.join(".gemini/antigravity/conversations/shared.db");
        fs::create_dir_all(stable_db.parent().unwrap()).unwrap();
        fs::write(&stable_db, b"x").unwrap();
        let insiders_dir = home.join(".gemini/antigravity-insiders/conversations");
        fs::create_dir_all(&insiders_dir).unwrap();
        std::os::unix::fs::symlink(&stable_db, insiders_dir.join("alias.db")).unwrap();

        let local = local_conversation_databases_in(home, false);
        assert_eq!(
            local.total(),
            1,
            "shared file counted per root: {:?}",
            local.dirs
        );
        assert_eq!(local.dirs.len(), 1);
        assert_eq!(local.dirs[0].path, stable_db.parent().unwrap());
    }

    #[test]
    #[serial]
    fn local_conversation_databases_uses_scanner_t3_and_orca_roots() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path();
        let t3_home = tempfile::tempdir().unwrap();
        let t3_db = t3_home
            .path()
            .join("userdata/providers/antigravity/profile-a/antigravity-acp/conversations/t3.db");
        fs::create_dir_all(t3_db.parent().unwrap()).unwrap();
        fs::write(&t3_db, b"x").unwrap();
        let orca_db = home
            .join("Library/Application Support/orca/agy-sessions/agent-1/conversations/orca.db");
        fs::create_dir_all(orca_db.parent().unwrap()).unwrap();
        fs::write(&orca_db, b"x").unwrap();
        let _t3_guard = EnvVarGuard::set(
            "T3CODE_HOME",
            t3_home.path().to_str().expect("temp paths are utf-8"),
        );

        let local = local_conversation_databases_in(home, true);
        let paths: Vec<PathBuf> = local.dirs.iter().map(|dir| dir.path.clone()).collect();
        assert!(
            paths.contains(&t3_db.parent().unwrap().to_path_buf()),
            "T3CODE_HOME provider root missing from status roots: {paths:?}"
        );
        assert!(
            paths.contains(&orca_db.parent().unwrap().to_path_buf()),
            "Orca agy-sessions root missing from status roots: {paths:?}"
        );
        assert_eq!(local.total(), 2);
    }

    #[test]
    fn status_hint_explains_direct_scan_when_local_databases_exist_without_rpc() {
        let hint = antigravity_status_hint(3, 0, 0);
        assert!(hint.contains("scanned automatically"));
        assert!(!hint.contains("Run `tokscale antigravity sync`"));
    }

    #[test]
    fn status_hint_guides_startup_when_no_local_data_exists() {
        let hint = antigravity_status_hint(0, 0, 0);
        assert!(hint.contains("No local conversation databases or cached sessions"));
        assert!(hint.contains("start Antigravity"));
    }

    #[test]
    fn extract_flag_value_supports_space_and_equals() {
        assert_eq!(
            extract_flag_value("binary --csrf_token abcd-1234", "--csrf_token"),
            Some("abcd-1234".to_string())
        );
        assert_eq!(
            extract_flag_value(
                "binary --extension_server_port=4321",
                "--extension_server_port"
            ),
            Some("4321".to_string())
        );
    }

    #[test]
    #[cfg(not(target_os = "windows"))]
    fn parse_port_from_line_reads_lsof_output() {
        assert_eq!(
            parse_port_from_line("proc 123 user 12u IPv4 0x0 0t0 TCP 127.0.0.1:41234 (LISTEN)"),
            Some(41234)
        );
    }

    #[test]
    fn windows_process_candidates_parse_powershell_json() {
        let output = r#"[
            {
                "ProcessId": 4242,
                "ParentProcessId": 100,
                "ExecutablePath": "C:\\Users\\me\\AppData\\Local\\Programs\\Antigravity\\language_server.exe",
                "CommandLine": "\"C:\\Users\\me\\AppData\\Local\\Programs\\Antigravity\\language_server.exe\" --app_data_dir antigravity --extension_server_port=49321 --csrf_token=abcdef0123456789abcdef0123456789"
            },
            {
                "ProcessId": 5000,
                "ParentProcessId": 100,
                "ExecutablePath": "C:\\Windows\\System32\\notepad.exe",
                "CommandLine": "notepad.exe --app_data_dir antigravity --extension_server_port=49322 --csrf_token=abcdef0123456789abcdef0123456789"
            }
        ]"#;

        let candidates = parse_windows_process_candidates(output).unwrap();
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].pid, 4242);
        assert_eq!(candidates[0].ppid, 100);
        assert_eq!(candidates[0].declared_port, Some(49321));
        assert_eq!(candidates[0].csrf_token, "abcdef0123456789abcdef0123456789");
    }

    #[test]
    fn windows_process_candidates_accept_single_json_object() {
        let output = r#"{
            "ProcessId": 4243,
            "ParentProcessId": 101,
            "ExecutablePath": null,
            "CommandLine": "\"C:\\Antigravity\\language_server.exe\" --extension_server_port 49323 --csrf_token abcdef0123456789abcdef0123456789"
        }"#;

        let candidates = parse_windows_process_candidates(output).unwrap();
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].pid, 4243);
        assert_eq!(candidates[0].declared_port, Some(49323));
    }

    #[test]
    fn windows_netstat_ports_filter_listeners_by_pid() {
        let output = r#"
  Proto  Local Address          Foreign Address        State           PID
  TCP    127.0.0.1:49321        0.0.0.0:0              LISTENING       4242
  TCP    [::1]:49322            [::]:0                 LISTENING       4242
  TCP    127.0.0.1:49323        0.0.0.0:0              ESTABLISHED     4242
  TCP    127.0.0.1:49324        0.0.0.0:0              LISTENING       5000
"#;

        assert_eq!(
            parse_windows_netstat_ports(output, 4242),
            vec![49321, 49322]
        );
    }

    #[test]
    fn windows_parse_port_from_address_ipv4() {
        assert_eq!(
            parse_port_from_windows_address("127.0.0.1:49321"),
            Some(49321)
        );
        assert_eq!(parse_port_from_windows_address("0.0.0.0:8080"), Some(8080));
    }

    #[test]
    fn windows_parse_port_from_address_ipv6() {
        assert_eq!(parse_port_from_windows_address("[::1]:49322"), Some(49322));
        assert_eq!(parse_port_from_windows_address("[::]:0"), Some(0));
    }

    #[test]
    fn windows_parse_port_from_address_invalid() {
        assert_eq!(parse_port_from_windows_address("no-colon"), None);
        assert_eq!(parse_port_from_windows_address("127.0.0.1:notaport"), None);
        assert_eq!(parse_port_from_windows_address(""), None);
    }

    #[test]
    fn windows_executable_path_looks_antigravity_matches_case_insensitively() {
        assert!(executable_path_looks_antigravity(
            r"C:\Users\me\AppData\Local\Programs\Antigravity\language_server.exe"
        ));
        assert!(executable_path_looks_antigravity(
            r"C:\ANTIGRAVITY\LANGUAGE_SERVER.EXE"
        ));
        assert!(executable_path_looks_antigravity(
            r"D:\tools\antigravity\app.exe"
        ));
        assert!(executable_path_looks_antigravity(
            r"C:\path\to\language_server.exe"
        ));
    }

    #[test]
    fn windows_executable_path_rejects_unrelated_programs() {
        assert!(!executable_path_looks_antigravity(
            r"C:\Windows\System32\notepad.exe"
        ));
        assert!(!executable_path_looks_antigravity(
            r"C:\Program Files\SomeApp\app.exe"
        ));
        assert!(!executable_path_looks_antigravity(""));
    }

    #[test]
    fn windows_command_line_executable_extracts_quoted_path() {
        assert!(command_line_executable_looks_antigravity(
            r#""C:\Antigravity\language_server.exe" --port=1234"#
        ));
        assert!(!command_line_executable_looks_antigravity(
            r#""C:\Windows\System32\notepad.exe" somefile.txt"#
        ));
    }

    #[test]
    fn windows_command_line_executable_extracts_unquoted_path() {
        assert!(command_line_executable_looks_antigravity(
            r"C:\Antigravity\language_server.exe --flag"
        ));
        assert!(!command_line_executable_looks_antigravity(
            r"notepad.exe file.txt"
        ));
    }

    #[test]
    fn windows_candidate_executable_ok_prefers_path_when_available() {
        assert!(windows_candidate_executable_ok(
            Some(r"C:\Programs\Antigravity\language_server.exe"),
            r#"notepad.exe --csrf_token=abc"#
        ));
        assert!(!windows_candidate_executable_ok(
            Some(r"C:\Windows\notepad.exe"),
            r#""C:\Antigravity\language_server.exe" --flag"#
        ));
    }

    #[test]
    fn windows_candidate_executable_ok_falls_back_to_command_line() {
        assert!(windows_candidate_executable_ok(
            None,
            r#""C:\Antigravity\language_server.exe" --csrf_token=abc"#
        ));
        assert!(windows_candidate_executable_ok(
            Some(""),
            r#""C:\path\language_server.exe" --flag"#
        ));
        assert!(windows_candidate_executable_ok(
            Some("   "),
            r#"C:\antigravity\app.exe"#
        ));
        assert!(!windows_candidate_executable_ok(
            None,
            r"notepad.exe file.txt"
        ));
    }

    /// Spawns a `sleep` process carrying the given variables so
    /// `process_env_csrf_token` has a real `/proc/<pid>/environ` to read.
    /// The inherited harness environment is cleared first, so a developer
    /// shell or CI runner that exports the Antigravity CSRF variables cannot
    /// leak a real token into fixtures that assert on absence: the child
    /// environment is exactly the fixture's pairs.
    #[cfg(target_os = "linux")]
    fn spawn_csrf_sleeper(envs: &[(&str, &str)]) -> KillOnDrop {
        use std::process::Command;
        let mut cmd = Command::new("sleep");
        cmd.arg("30");
        cmd.env_clear();
        for (name, value) in envs {
            cmd.env(name, value);
        }
        KillOnDrop(cmd.spawn().expect("spawn sleeper"))
    }

    /// /proc/<pid>/environ can read back empty until the child's exec
    /// settles after posix_spawn, so poll until a marker variable is
    /// visible instead of asserting on the first instant.
    #[cfg(target_os = "linux")]
    fn wait_for_sleeper_environ(guard: &KillOnDrop) -> bool {
        let needle = b"TOKSCALE_TEST_ENV_SETTLED=1";
        for _ in 0..50 {
            if let Ok(environ) = std::fs::read(format!("/proc/{}/environ", guard.0.id())) {
                if environ
                    .split(|byte| *byte == 0)
                    .any(|entry| entry == needle)
                {
                    return true;
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        false
    }

    /// Regression: the fixture sleeper must run with exactly the environment
    /// the fixture specifies. `Command` otherwise inherits the whole harness
    /// environment, and a shell or CI runner that exports the Antigravity
    /// CSRF variables would hand a real token to fixtures that assert on
    /// absence. Exact equality (not mere absence of the two names) fails on
    /// every machine if the environment clearing is removed.
    #[cfg(target_os = "linux")]
    #[test]
    fn spawn_csrf_sleeper_environment_is_exactly_the_fixture() {
        let guard = spawn_csrf_sleeper(&[("TOKSCALE_TEST_ENV_SETTLED", "1")]);
        assert!(wait_for_sleeper_environ(&guard));
        assert_eq!(process_env_csrf_token(guard.0.id()), None);
        let environ = std::fs::read(format!("/proc/{}/environ", guard.0.id())).unwrap();
        let mut entries: Vec<Vec<u8>> = environ
            .split(|byte| *byte == 0)
            .filter(|entry| !entry.is_empty())
            .map(|entry| entry.to_vec())
            .collect();
        entries.sort();
        assert_eq!(
            entries,
            vec![b"TOKSCALE_TEST_ENV_SETTLED=1".to_vec()],
            "fixture sleeper inherited environment entries"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn process_env_csrf_token_reads_server_token_from_environment() {
        let guard = spawn_csrf_sleeper(&[
            ("TOKSCALE_TEST_ENV_SETTLED", "1"),
            (
                "ANTIGRAVITY_SERVER_CSRF_TOKEN",
                "48bae936-eab4-4b1d-afdb-3d20ca8ec785",
            ),
        ]);
        assert!(wait_for_sleeper_environ(&guard));
        assert_eq!(
            process_env_csrf_token(guard.0.id()).as_deref(),
            Some("48bae936-eab4-4b1d-afdb-3d20ca8ec785")
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn process_env_csrf_token_falls_back_to_agent_token() {
        let guard = spawn_csrf_sleeper(&[
            ("TOKSCALE_TEST_ENV_SETTLED", "1"),
            ("ANTIGRAVITY_CSRF_TOKEN", "0f1e2d3c4b5a69788796a5b4c3d2e1f0"),
        ]);
        assert!(wait_for_sleeper_environ(&guard));
        assert_eq!(
            process_env_csrf_token(guard.0.id()).as_deref(),
            Some("0f1e2d3c4b5a69788796a5b4c3d2e1f0")
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn process_env_csrf_token_prefers_server_token_over_agent_token() {
        let guard = spawn_csrf_sleeper(&[
            ("TOKSCALE_TEST_ENV_SETTLED", "1"),
            (
                "ANTIGRAVITY_SERVER_CSRF_TOKEN",
                "48bae936-eab4-4b1d-afdb-3d20ca8ec785",
            ),
            ("ANTIGRAVITY_CSRF_TOKEN", "0f1e2d3c4b5a69788796a5b4c3d2e1f0"),
        ]);
        assert!(wait_for_sleeper_environ(&guard));
        assert_eq!(
            process_env_csrf_token(guard.0.id()).as_deref(),
            Some("48bae936-eab4-4b1d-afdb-3d20ca8ec785")
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn process_env_csrf_token_rejects_short_and_non_hex_values() {
        let guard = spawn_csrf_sleeper(&[
            ("TOKSCALE_TEST_ENV_SETTLED", "1"),
            ("ANTIGRAVITY_SERVER_CSRF_TOKEN", "too-short"),
            (
                "ANTIGRAVITY_CSRF_TOKEN",
                "zzzzzzzz-zzzz-zzzz-zzzz-zzzzzzzzzzzz",
            ),
        ]);
        assert!(wait_for_sleeper_environ(&guard));
        assert_eq!(process_env_csrf_token(guard.0.id()), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn process_env_csrf_token_skips_invalid_server_token_for_valid_agent_token() {
        let guard = spawn_csrf_sleeper(&[
            ("TOKSCALE_TEST_ENV_SETTLED", "1"),
            ("ANTIGRAVITY_SERVER_CSRF_TOKEN", "too-short"),
            ("ANTIGRAVITY_CSRF_TOKEN", "0f1e2d3c4b5a69788796a5b4c3d2e1f0"),
        ]);
        assert!(wait_for_sleeper_environ(&guard));
        assert_eq!(
            process_env_csrf_token(guard.0.id()).as_deref(),
            Some("0f1e2d3c4b5a69788796a5b4c3d2e1f0")
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn process_env_csrf_token_ignores_unrelated_variables() {
        let guard = spawn_csrf_sleeper(&[
            ("TOKSCALE_TEST_ENV_SETTLED", "1"),
            ("OTHER_TOKEN", "48bae936-eab4-4b1d-afdb-3d20ca8ec785"),
        ]);
        assert!(wait_for_sleeper_environ(&guard));
        assert_eq!(process_env_csrf_token(guard.0.id()), None);
    }

    #[cfg(target_os = "linux")]
    struct KillOnDrop(std::process::Child);

    #[cfg(target_os = "linux")]
    impl Drop for KillOnDrop {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    #[cfg(unix)]
    #[test]
    fn daemon_connection_reads_private_hub_record() {
        use std::os::unix::fs::PermissionsExt;

        let temp_dir = tempfile::tempdir().unwrap();
        let path = temp_dir.path().join("hub_64053.json");
        fs::write(
            &path,
            serde_json::json!({
                "pid": std::process::id(),
                "httpsPort": 64052,
                "httpPort": 64053,
                "csrfToken": "0123456789abcdef0123456789abcdef"
            })
            .to_string(),
        )
        .unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();

        let candidate = read_daemon_connection(&path).unwrap();
        assert_eq!(candidate.pid, std::process::id());
        assert_eq!(candidate.declared_port, Some(64053));
        assert_eq!(candidate.csrf_token, "0123456789abcdef0123456789abcdef");
        assert_eq!(
            cached_rpc_transport(candidate.pid, candidate.declared_port.unwrap()),
            Some(RpcTransport::PlainHttp)
        );
    }

    #[cfg(unix)]
    #[test]
    fn daemon_connection_rejects_group_readable_record() {
        use std::os::unix::fs::PermissionsExt;

        let temp_dir = tempfile::tempdir().unwrap();
        let path = temp_dir.path().join("hub_64053.json");
        fs::write(
            &path,
            serde_json::json!({
                "pid": std::process::id(),
                "httpPort": 64053,
                "csrfToken": "0123456789abcdef0123456789abcdef"
            })
            .to_string(),
        )
        .unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();

        assert!(read_daemon_connection(&path).is_none());
    }

    #[cfg(unix)]
    #[test]
    fn daemon_connection_rejects_dead_process() {
        use std::os::unix::fs::PermissionsExt;

        let temp_dir = tempfile::tempdir().unwrap();
        let path = temp_dir.path().join("hub_64053.json");
        fs::write(
            &path,
            serde_json::json!({
                "pid": 999_999,
                "httpPort": 64053,
                "csrfToken": "0123456789abcdef0123456789abcdef"
            })
            .to_string(),
        )
        .unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();

        assert!(read_daemon_connection(&path).is_none());
    }

    #[test]
    fn is_antigravity_process_matches_language_server_variants() {
        assert!(is_antigravity_process(
            "language_server.exe --app_data_dir antigravity --port=1234"
        ));
        assert!(is_antigravity_process(
            "/Applications/Antigravity.app/Contents/MacOS/language_server --flag"
        ));
        assert!(is_antigravity_process(
            r"C:\Users\me\AppData\Local\Antigravity\language_server.exe --flag"
        ));
    }

    #[test]
    fn is_antigravity_process_matches_directory_patterns() {
        assert!(is_antigravity_process(
            "/home/user/.config/antigravity/server"
        ));
        assert!(is_antigravity_process(
            r"C:\Programs\antigravity\server.exe"
        ));
    }

    #[test]
    fn is_antigravity_process_rejects_unrelated_commands() {
        assert!(!is_antigravity_process("notepad.exe somefile.txt"));
        assert!(!is_antigravity_process("language_server --other_app"));
        assert!(!is_antigravity_process("some_other_gravity_app"));
        assert!(!is_antigravity_process(""));
    }

    #[test]
    fn normalize_trajectory_summary_prefers_expected_fields() {
        let value = serde_json::json!({
            "cascadeId": "session-123",
            "lastModifiedTime": "2026-03-24T10:00:00Z",
            "stepCount": 9
        });

        let summary = normalize_trajectory_summary(&value, "pid:1:port:1000").unwrap();
        assert_eq!(summary.session_id, "session-123");
        assert_eq!(summary.step_count, Some(9));
        assert_eq!(summary.connection_fingerprint, "pid:1:port:1000");
        assert!(summary.last_modified_ms.is_some());
    }

    #[test]
    fn session_artifact_file_stem_avoids_collisions_for_sanitized_ids() {
        let left = session_artifact_file_stem("session/one");
        let right = session_artifact_file_stem("session:one");

        assert_ne!(left, right);
        assert!(left.starts_with("session-one-"));
        assert!(right.starts_with("session-one-"));
    }

    #[test]
    fn parse_chunk_size_line_supports_extensions() {
        assert_eq!(parse_chunk_size_line("1a;foo=bar\r\n").unwrap(), 26);
    }

    #[test]
    fn parse_chunk_size_line_rejects_invalid_sizes() {
        let err = parse_chunk_size_line("bogus\r\n").unwrap_err();
        assert!(err.to_string().contains("Invalid chunk size line"));
    }

    #[test]
    fn merge_summary_prefers_better_entries() {
        let mut merged = HashMap::new();
        merge_summary(
            &mut merged,
            TrajectorySummary {
                session_id: "session-1".to_string(),
                last_modified_ms: Some(10),
                step_count: Some(1),
                connection_fingerprint: "pid:1:port:1111".to_string(),
            },
        );
        merge_summary(
            &mut merged,
            TrajectorySummary {
                session_id: "session-1".to_string(),
                last_modified_ms: Some(20),
                step_count: Some(3),
                connection_fingerprint: "pid:2:port:2222".to_string(),
            },
        );

        let summary = merged.get("session-1").unwrap();
        assert_eq!(summary.last_modified_ms, Some(20));
        assert_eq!(summary.step_count, Some(3));
        assert_eq!(summary.connection_fingerprint, "pid:2:port:2222");
    }

    #[test]
    #[cfg(not(target_os = "windows"))]
    fn run_port_query_treats_missing_lsof_as_empty() {
        let ports = run_port_query(
            "__tokscale_missing_lsof__",
            "lsof",
            &["-Pan", "-p", "1", "-i"],
        )
        .unwrap();

        assert!(ports.is_empty());
    }

    #[test]
    fn candidate_probe_ports_falls_back_to_declared_port() {
        let candidate = ProcessCandidate {
            pid: 1,
            ppid: 0,
            declared_port: Some(4242),
            csrf_token: "token".to_string(),
        };

        assert_eq!(candidate_probe_ports(&candidate, Vec::new()), vec![4242]);
        assert_eq!(candidate_probe_ports(&candidate, vec![4242]), vec![4242]);
        assert_eq!(
            candidate_probe_ports(&candidate, vec![5555, 6666]),
            vec![4242, 5555, 6666]
        );
    }

    #[test]
    fn antigravity_process_detection_accepts_antigravity_ide_language_server() {
        assert!(is_antigravity_process(
            "/opt/antigravity-ide/resources/app/extensions/antigravity/bin/language_server_linux_x64 --csrf_token abc --app_data_dir antigravity-ide"
        ));
    }

    #[test]
    fn normalize_session_metadata_emits_meta_and_usage_rows() {
        let metadata = vec![serde_json::json!({
            "chatModel": {
                "responseModel": "claude-sonnet-4.6",
                "chatStartMetadata": { "createdAt": "2026-03-24T10:00:00Z" },
                "retryInfos": [{
                    "usage": {
                        "inputTokens": 10,
                        "outputTokens": 5,
                        "cacheReadTokens": 2,
                        "thinkingOutputTokens": 1,
                        "responseId": "resp-1"
                    }
                }]
            }
        })];

        let lines = normalize_session_metadata("session-1", &metadata).unwrap();
        assert_eq!(lines.len(), 2);
        assert!(lines
            .iter()
            .any(|line| line.contains("\"type\":\"session_meta\"")));
        assert!(lines.iter().any(|line| line.contains("\"type\":\"usage\"")));
        let usage: Value = serde_json::from_str(&lines[1]).unwrap();
        // When responseOutputTokens is omitted, output falls back to outputTokens - thinkingOutputTokens.
        assert_eq!(usage.get("output").and_then(Value::as_i64), Some(4));
        assert_eq!(usage.get("reasoning").and_then(Value::as_i64), Some(1));
        assert_eq!(usage.get("cacheWrite").and_then(Value::as_i64), Some(0));
    }

    #[test]
    fn normalize_session_metadata_reads_response_output_and_cache_write_tokens() {
        let metadata = vec![serde_json::json!({
            "chatModel": {
                "responseModel": "claude-sonnet-4.6",
                "chatStartMetadata": { "createdAt": "2026-03-24T10:00:00Z" },
                "retryInfos": [{
                    "usage": {
                        "inputTokens": 100,
                        "outputTokens": 340,
                        "responseOutputTokens": 300,
                        "thinkingOutputTokens": 40,
                        "cacheReadTokens": 16000,
                        "cacheWriteTokens": 125,
                        "responseId": "resp-explicit"
                    }
                }]
            }
        })];

        let lines = normalize_session_metadata("session-1", &metadata).unwrap();
        let usage: Value = serde_json::from_str(&lines[1]).unwrap();
        assert_eq!(usage.get("input").and_then(Value::as_i64), Some(100));
        assert_eq!(usage.get("output").and_then(Value::as_i64), Some(300));
        assert_eq!(usage.get("reasoning").and_then(Value::as_i64), Some(40));
        assert_eq!(usage.get("cacheRead").and_then(Value::as_i64), Some(16000));
        assert_eq!(usage.get("cacheWrite").and_then(Value::as_i64), Some(125));
    }

    #[test]
    fn normalize_session_metadata_falls_back_when_response_output_is_not_a_number() {
        for response_output in [
            serde_json::Value::Null,
            serde_json::json!({}),
            serde_json::json!("n/a"),
            serde_json::json!([300]),
        ] {
            let metadata = vec![serde_json::json!({
                "chatModel": {
                    "responseModel": "claude-sonnet-4.6",
                    "chatStartMetadata": { "createdAt": "2026-03-24T10:00:00Z" },
                    "retryInfos": [{
                        "usage": {
                            "inputTokens": 100,
                            "outputTokens": 340,
                            "responseOutputTokens": response_output.clone(),
                            "thinkingOutputTokens": 40,
                            "responseId": "resp-no-response-output"
                        }
                    }]
                }
            })];

            let lines = normalize_session_metadata("session-1", &metadata).unwrap();
            let usage: Value = serde_json::from_str(&lines[1]).unwrap();
            assert_eq!(usage.get("input").and_then(Value::as_i64), Some(100));
            assert_eq!(
                usage.get("output").and_then(Value::as_i64),
                Some(300),
                "responseOutputTokens: {response_output}"
            );
            assert_eq!(usage.get("reasoning").and_then(Value::as_i64), Some(40));
        }
    }

    #[test]
    fn normalize_session_metadata_reads_string_response_output_tokens() {
        // int64 fields arrive as JSON strings from protobuf-backed RPCs.
        let metadata = vec![serde_json::json!({
            "chatModel": {
                "responseModel": "claude-sonnet-4.6",
                "chatStartMetadata": { "createdAt": "2026-03-24T10:00:00Z" },
                "retryInfos": [{
                    "usage": {
                        "inputTokens": "100",
                        "outputTokens": "340",
                        "responseOutputTokens": "0",
                        "thinkingOutputTokens": "40",
                        "responseId": "resp-string-out"
                    }
                }]
            }
        })];

        let lines = normalize_session_metadata("session-1", &metadata).unwrap();
        let usage: Value = serde_json::from_str(&lines[1]).unwrap();
        assert_eq!(usage.get("output").and_then(Value::as_i64), Some(0));
        assert_eq!(usage.get("reasoning").and_then(Value::as_i64), Some(40));
    }

    #[test]
    fn normalize_session_metadata_accepts_numeric_retry_timestamps() {
        let metadata = vec![serde_json::json!({
            "chatModel": {
                "responseModel": "claude-sonnet-4.6",
                "retryInfos": [{
                    "usage": {
                        "inputTokens": 10,
                        "outputTokens": 5,
                        "cacheReadTokens": 2,
                        "thinkingOutputTokens": 1,
                        "timestamp": 1_711_447_200_000_i64,
                        "responseId": "resp-1"
                    }
                }]
            }
        })];

        let lines = normalize_session_metadata("session-1", &metadata).unwrap();
        let usage: Value = serde_json::from_str(&lines[1]).unwrap();
        assert_eq!(
            usage.get("timestamp").and_then(Value::as_i64),
            Some(1_711_447_200_000)
        );
    }

    #[test]
    fn standalone_usage_uses_matching_trajectory_step_timestamp() {
        let metadata = vec![
            serde_json::json!({
                "chatModel": {
                    "responseModel": "gemini-3.7-flash",
                    "retryInfos": [{
                        "usage": {
                            "inputTokens": 10,
                            "outputTokens": 5,
                            "thinkingOutputTokens": 1,
                            "responseId": "response-1",
                            "messageId": "message-1"
                        }
                    }]
                }
            }),
            serde_json::json!({
                "chatModel": {
                    "responseModel": "gemini-3.7-flash",
                    "retryInfos": [{
                        "usage": {
                            "inputTokens": 20,
                            "outputTokens": 7,
                            "thinkingOutputTokens": 2,
                            "responseId": "response-2",
                            "messageId": "message-2"
                        }
                    }]
                }
            }),
        ];
        let trajectory = serde_json::json!({
            "trajectory": {
                "steps": [
                    {
                        "metadata": {
                            "createdAt": "2026-08-19T06:34:26.163405500Z",
                            "modelUsage": {
                                "responseId": "response-1",
                                "messageId": "message-1"
                            }
                        }
                    },
                    {
                        "metadata": {
                            "createdAt": "2026-08-19T07:16:35.787801300Z",
                            "modelUsage": {
                                "responseId": "response-2",
                                "messageId": "message-2"
                            }
                        }
                    }
                ]
            }
        });

        let timestamps = usage_timestamps_from_trajectory(&trajectory);
        let lines = normalize_session_metadata_with_timestamps("session-1", &metadata, &timestamps)
            .unwrap();
        let usages: Vec<Value> = lines
            .iter()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .filter(|value| value.get("type").and_then(Value::as_str) == Some("usage"))
            .collect();

        assert_eq!(usages.len(), 2);
        assert_eq!(
            usages[0].get("timestamp").and_then(Value::as_i64),
            parse_timestamp_value(&serde_json::json!("2026-08-19T06:34:26.163405500Z"))
        );
        assert_eq!(
            usages[1].get("timestamp").and_then(Value::as_i64),
            parse_timestamp_value(&serde_json::json!("2026-08-19T07:16:35.787801300Z"))
        );
    }

    #[test]
    fn standalone_usage_falls_back_to_matching_message_id() {
        let metadata = vec![serde_json::json!({
            "chatModel": {
                "responseModel": "gemini-3.7-flash",
                "retryInfos": [{
                    "usage": {
                        "inputTokens": 10,
                        "outputTokens": 5,
                        "messageId": "message-1"
                    }
                }]
            }
        })];
        let trajectory = serde_json::json!({
            "trajectory": {
                "steps": [{
                    "metadata": {
                        "createdAt": "2026-08-19T06:34:26.163405500Z",
                        "modelUsage": {
                            "responseId": "response-1",
                            "messageId": "message-1"
                        }
                    }
                }]
            }
        });

        let timestamps = usage_timestamps_from_trajectory(&trajectory);
        let lines = normalize_session_metadata_with_timestamps("session-1", &metadata, &timestamps)
            .unwrap();
        let usage: Value = serde_json::from_str(&lines[1]).unwrap();

        assert_eq!(
            usage.get("timestamp").and_then(Value::as_i64),
            parse_timestamp_value(&serde_json::json!("2026-08-19T06:34:26.163405500Z"))
        );
        // The identity that matched has to reach the artifact, or a later
        // sync that fails enrichment cannot key this timestamp back.
        assert_eq!(usage["messageId"], "message-1");
        assert_eq!(usage["responseId"], Value::Null);
    }

    #[test]
    fn direct_usage_timestamp_precedes_matching_trajectory_timestamp() {
        let metadata = vec![serde_json::json!({
            "chatModel": {
                "responseModel": "gemini-3.7-flash",
                "retryInfos": [{
                    "usage": {
                        "inputTokens": 10,
                        "outputTokens": 5,
                        "createdAt": "2026-08-19T06:30:00Z",
                        "responseId": "response-1"
                    }
                }]
            }
        })];
        let trajectory = serde_json::json!({
            "trajectory": {
                "steps": [{
                    "metadata": {
                        "createdAt": "2026-08-19T06:34:26.163405500Z",
                        "modelUsage": { "responseId": "response-1" }
                    }
                }]
            }
        });

        let timestamps = usage_timestamps_from_trajectory(&trajectory);
        let lines = normalize_session_metadata_with_timestamps("session-1", &metadata, &timestamps)
            .unwrap();
        let usage: Value = serde_json::from_str(&lines[1]).unwrap();

        assert_eq!(
            usage.get("timestamp").and_then(Value::as_i64),
            parse_timestamp_value(&serde_json::json!("2026-08-19T06:30:00Z"))
        );
    }

    #[test]
    fn trajectory_timestamp_lookup_keeps_earliest_duplicate_step() {
        let trajectory = serde_json::json!({
            "trajectory": {
                "steps": [
                    {
                        "metadata": {
                            "createdAt": "2026-08-19T06:35:00Z",
                            "modelUsage": { "responseId": "response-1" }
                        }
                    },
                    {
                        "metadata": {
                            "createdAt": "2026-08-19T06:34:00Z",
                            "modelUsage": { "responseId": "response-1" }
                        }
                    }
                ]
            }
        });
        let usage = serde_json::json!({ "responseId": "response-1" });

        let timestamps = usage_timestamps_from_trajectory(&trajectory);

        assert_eq!(
            timestamp_for_usage(&usage, &timestamps),
            parse_timestamp_value(&serde_json::json!("2026-08-19T06:34:00Z"))
        );
    }

    #[test]
    fn resolved_ide_metadata_does_not_request_trajectory_timestamps() {
        let metadata = vec![serde_json::json!({
            "chatModel": {
                "chatStartMetadata": { "createdAt": "2026-08-19T06:30:00Z" },
                "retryInfos": [{
                    "usage": { "inputTokens": 10, "outputTokens": 5 }
                }]
            }
        })];

        assert!(!session_metadata_needs_trajectory_timestamps(&metadata));
    }

    #[test]
    fn stale_relative_paths_finds_removed_artifacts() {
        let previous = sample_manifest();
        let next = AntigravityManifest::default();
        assert_eq!(
            stale_relative_paths(&previous, &next),
            vec!["sessions/session-1.jsonl".to_string()]
        );
    }

    /// The same artifact is spelled `sessions\<id>.jsonl` in a manifest written
    /// on Windows and `sessions/<id>.jsonl` in one written on Unix, so a
    /// textual compare calls the old spelling stale while the new spelling is
    /// still live. Both sides must be keyed the same way `delete_artifact_relative_path`
    /// resolves them.
    #[test]
    fn stale_relative_paths_ignores_separator_spelling() {
        let mut previous = sample_manifest();
        previous.sessions[0].artifact_path = "sessions\\session-1.jsonl".to_string();
        let next = sample_manifest();

        assert!(stale_relative_paths(&previous, &next).is_empty());
    }

    #[test]
    #[serial]
    fn cleanup_stale_session_artifacts_removes_legacy_files_after_migration() {
        let temp_dir = tempfile::tempdir().unwrap();
        let _env = TestEnvGuard::redirect_to(temp_dir.path());

        let sessions_dir = get_antigravity_sessions_dir().unwrap();
        std::fs::create_dir_all(&sessions_dir).unwrap();

        let legacy_relative = "sessions/session-one.jsonl".to_string();
        let legacy_path = get_antigravity_cache_dir().unwrap().join(&legacy_relative);
        std::fs::write(&legacy_path, "legacy\n").unwrap();

        let new_path = write_session_artifact("session/one", "new\n").unwrap();
        let new_relative = to_relative_artifact_path(&new_path).unwrap();

        let previous = AntigravityManifest {
            sessions: vec![ManifestSessionEntry {
                session_id: "session/one".to_string(),
                artifact_path: legacy_relative,
                last_modified_ms: None,
                step_count: None,
                connection_fingerprint: "pid:1:port:1111".to_string(),
                artifact_hash: None,
            }],
            ..AntigravityManifest::default()
        };
        let next = AntigravityManifest {
            sessions: vec![ManifestSessionEntry {
                session_id: "session/one".to_string(),
                artifact_path: new_relative,
                last_modified_ms: None,
                step_count: None,
                connection_fingerprint: "pid:1:port:1111".to_string(),
                artifact_hash: None,
            }],
            ..AntigravityManifest::default()
        };

        cleanup_stale_session_artifacts(&previous, &next).unwrap();
        assert!(!legacy_path.exists());
        assert!(new_path.exists());
    }

    /// Cleanup runs *after* `save_antigravity_manifest`, so anything it deletes
    /// is gone while the manifest still advertises it. A manifest carried from
    /// Windows spells the entry `sessions\<id>.jsonl` and the re-sync on Unix
    /// rewrites it to `sessions/<id>.jsonl`; those are the same file, and
    /// retiring the old spelling would silently destroy the artifact the new
    /// manifest points at.
    #[test]
    #[serial]
    fn cleanup_stale_session_artifacts_keeps_a_live_artifact_respelled_across_platforms() {
        let temp_dir = tempfile::tempdir().unwrap();
        let _env = TestEnvGuard::redirect_to(temp_dir.path());

        let sessions_dir = get_antigravity_sessions_dir().unwrap();
        std::fs::create_dir_all(&sessions_dir).unwrap();
        let artifact = sessions_dir.join("session-one.jsonl");
        std::fs::write(&artifact, "live\n").unwrap();

        let entry = |artifact_path: &str| ManifestSessionEntry {
            session_id: "session-one".to_string(),
            artifact_path: artifact_path.to_string(),
            last_modified_ms: None,
            step_count: None,
            connection_fingerprint: "pid:1:port:1111".to_string(),
            artifact_hash: None,
        };

        let previous = AntigravityManifest {
            sessions: vec![entry("sessions\\session-one.jsonl")],
            ..AntigravityManifest::default()
        };
        let next = AntigravityManifest {
            sessions: vec![entry("sessions/session-one.jsonl")],
            ..AntigravityManifest::default()
        };

        cleanup_stale_session_artifacts(&previous, &next).unwrap();
        assert!(
            artifact.exists(),
            "cleanup deleted an artifact the new manifest still references"
        );
    }

    #[test]
    #[serial]
    fn delete_artifact_relative_path_rejects_paths_outside_cache_root() {
        let temp_dir = tempfile::tempdir().unwrap();
        let _env = TestEnvGuard::redirect_to(temp_dir.path());

        let err = delete_artifact_relative_path("../outside.jsonl").unwrap_err();
        assert!(err.to_string().contains("cache root"));

        let absolute = temp_dir.path().join("outside.jsonl");
        let err = delete_artifact_relative_path(absolute.to_str().unwrap()).unwrap_err();
        assert!(err.to_string().contains("cache root"));

        let err = delete_artifact_relative_path("manifest.json").unwrap_err();
        assert!(err.to_string().contains("session artifact"));
    }

    /// A manifest written on Windows stores `sessions\<id>.jsonl`, because
    /// `to_relative_artifact_path` renders with the native separator. Rejecting
    /// that form made `cleanup_stale_session_artifacts` — and with it the whole
    /// `antigravity sync` — fail on every run that had an artifact to retire.
    #[test]
    #[serial]
    fn delete_artifact_relative_path_accepts_windows_separators() {
        let temp_dir = tempfile::tempdir().unwrap();
        let _env = TestEnvGuard::redirect_to(temp_dir.path());

        let sessions_dir = get_antigravity_sessions_dir().unwrap();
        std::fs::create_dir_all(&sessions_dir).unwrap();
        let artifact = sessions_dir.join("session-one.jsonl");
        std::fs::write(&artifact, "{}\n").unwrap();

        assert!(delete_artifact_relative_path("sessions\\session-one.jsonl").unwrap());
        assert!(!artifact.exists());
    }

    /// Normalising separators before the component check also closes a hole on
    /// Unix, where `Path` reads `..\..\outside.jsonl` as a single file name and
    /// never sees a `ParentDir` component.
    #[test]
    #[serial]
    fn delete_artifact_relative_path_rejects_backslash_traversal() {
        let temp_dir = tempfile::tempdir().unwrap();
        let _env = TestEnvGuard::redirect_to(temp_dir.path());

        let err = delete_artifact_relative_path("..\\..\\outside.jsonl").unwrap_err();
        assert!(err.to_string().contains("cache root"));

        let err = delete_artifact_relative_path("sessions\\..\\..\\outside.jsonl").unwrap_err();
        assert!(err.to_string().contains("cache root"));
    }

    #[test]
    #[serial]
    #[cfg(unix)]
    fn delete_artifact_relative_path_rejects_symlink_escape() {
        use std::os::unix::fs::symlink;

        let temp_dir = tempfile::tempdir().unwrap();
        let _env = TestEnvGuard::redirect_to(temp_dir.path());

        let cache_dir = get_antigravity_cache_dir().unwrap();
        let sessions_dir = cache_dir.join("sessions");
        std::fs::create_dir_all(&sessions_dir).unwrap();

        let outside_dir = temp_dir.path().join("escape");
        std::fs::create_dir_all(&outside_dir).unwrap();
        let outside_file = outside_dir.join("secret.jsonl");
        std::fs::write(&outside_file, "secret").unwrap();

        let symlink_path = sessions_dir.join("escape.jsonl");
        symlink(&outside_file, &symlink_path).unwrap();

        let err = delete_artifact_relative_path("sessions/escape.jsonl").unwrap_err();
        assert!(err.to_string().contains("sessions cache root"));
        assert!(outside_file.exists());
    }

    #[test]
    #[serial]
    fn filesystem_scan_finds_brain_and_conversation_candidates() {
        let temp_dir = tempfile::tempdir().unwrap();
        let _env = TestEnvGuard::redirect_to(temp_dir.path());

        let legacy_root = temp_dir.path().join(".gemini/antigravity");
        std::fs::create_dir_all(legacy_root.join("brain/session-a")).unwrap();
        std::fs::create_dir_all(legacy_root.join("brain/session-b")).unwrap();
        std::fs::create_dir_all(legacy_root.join("conversations")).unwrap();
        std::fs::write(legacy_root.join("conversations/session-c.pb"), b"pb").unwrap();

        let ide_root = temp_dir.path().join(".gemini/antigravity-ide");
        std::fs::create_dir_all(ide_root.join("brain/session-d")).unwrap();
        std::fs::create_dir_all(ide_root.join("conversations")).unwrap();
        std::fs::write(ide_root.join("conversations/session-e.pb"), b"pb").unwrap();

        let backup_root = temp_dir.path().join(".gemini/antigravity-backup");
        std::fs::create_dir_all(backup_root.join("conversations")).unwrap();
        std::fs::write(backup_root.join("conversations/session-f.pb"), b"pb").unwrap();

        let candidates = scan_filesystem_session_candidates().unwrap();
        let ids: Vec<String> = candidates
            .into_iter()
            .map(|candidate| candidate.session_id)
            .collect();
        assert!(ids.contains(&"session-a".to_string()));
        assert!(ids.contains(&"session-b".to_string()));
        assert!(ids.contains(&"session-c".to_string()));
        assert!(ids.contains(&"session-d".to_string()));
        assert!(ids.contains(&"session-e".to_string()));
        assert!(ids.contains(&"session-f".to_string()));
    }

    #[test]
    fn merge_export_candidates_keeps_summary_filesystem_and_manifest_union() {
        let manifest = sample_manifest();
        let summaries = vec![TrajectorySummary {
            session_id: "session-2".to_string(),
            last_modified_ms: Some(200),
            step_count: Some(3),
            connection_fingerprint: "pid:2:port:2222".to_string(),
        }];
        let filesystem = vec![SessionCandidate {
            session_id: "session-3".to_string(),
            last_modified_ms: Some(300),
            artifact_path: None,
        }];

        let merged = merge_export_candidates(&manifest, &summaries, &filesystem);
        let ids: Vec<String> = merged
            .into_iter()
            .map(|candidate| candidate.session_id)
            .collect();
        assert!(ids.contains(&"session-1".to_string()));
        assert!(ids.contains(&"session-2".to_string()));
        assert!(ids.contains(&"session-3".to_string()));
    }

    #[test]
    #[serial]
    fn manifest_round_trip_and_artifact_write() {
        let temp_dir = tempfile::tempdir().unwrap();
        let _env = TestEnvGuard::redirect_to(temp_dir.path());

        let manifest = sample_manifest();
        save_antigravity_manifest(&manifest).unwrap();
        let loaded = load_antigravity_manifest().unwrap();
        assert_eq!(loaded.sessions.len(), 1);
        assert_eq!(loaded.connections.len(), 1);

        let artifact_path = write_session_artifact("session/one", "{}\n").unwrap();
        assert!(artifact_path.exists());
        assert!(artifact_path
            .file_name()
            .and_then(|value| value.to_str())
            .is_some_and(|value| value.starts_with("session-one-")));

        let cache_dir = get_antigravity_cache_dir().unwrap();
        let relative = artifact_path
            .strip_prefix(cache_dir)
            .unwrap()
            .to_string_lossy()
            .to_string();
        assert!(delete_session_artifact(&relative).unwrap());
        assert!(!artifact_path.exists());
    }

    use std::net::TcpListener;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{mpsc, Arc};
    use std::thread;

    fn serve_once(body: Vec<u8>, headers_extra: &str) -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let header_owned = headers_extra.to_string();
        thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 4096];
            let _ = std::io::Read::read(&mut stream, &mut buf);
            let response = format!(
                "HTTP/1.1 200 OK\r\n{}Connection: close\r\n\r\n",
                header_owned
            );
            let _ = stream.write_all(response.as_bytes());
            let _ = stream.write_all(&body);
        });
        port
    }

    /// Listener that classifies each connection by its first byte and then
    /// closes without answering: a TLS ClientHello starts with 0x16, a
    /// plaintext Connect POST with `P`. Closing silently is what makes the
    /// wrong-transport leg expensive in production, and it lets these tests
    /// count the legs that were actually attempted.
    fn serve_once_with_status(status: &str, body: &str) -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let status = status.to_string();
        let body = body.to_string();
        thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 4096];
            let _ = std::io::Read::read(&mut stream, &mut buf);
            write!(
                stream,
                "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        });
        port
    }

    fn serve_transport_counter() -> (u16, Arc<AtomicUsize>, Arc<AtomicUsize>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let plaintext = Arc::new(AtomicUsize::new(0));
        let tls = Arc::new(AtomicUsize::new(0));
        let (plaintext_seen, tls_seen) = (Arc::clone(&plaintext), Arc::clone(&tls));
        thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { break };
                let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
                let mut first = [0_u8; 1];
                match std::io::Read::read(&mut stream, &mut first) {
                    Ok(1) if first[0] == 0x16 => tls_seen.fetch_add(1, Ordering::SeqCst),
                    Ok(1) => plaintext_seen.fetch_add(1, Ordering::SeqCst),
                    _ => 0,
                };
            }
        });
        (port, plaintext, tls)
    }

    fn wait_for_at_least(counter: &AtomicUsize, target: usize) -> usize {
        for _ in 0..100 {
            let seen = counter.load(Ordering::SeqCst);
            if seen >= target {
                return seen;
            }
            thread::sleep(Duration::from_millis(20));
        }
        counter.load(Ordering::SeqCst)
    }

    #[test]
    fn http_client_error_does_not_retry_https() {
        let port = serve_once_with_status("404 Not Found", r#"{"code":"not_found"}"#);
        let connection = AntigravityConnection {
            pid: 1,
            port,
            csrf_token: "token".to_string(),
            fingerprint: format!("pid:1:port:{port}"),
        };

        let result = rpc_request(
            &connection,
            "GetCascadeTrajectoryGeneratorMetadata",
            &serde_json::json!({}),
        );
        assert_eq!(result.unwrap(), Value::Null);
        assert_eq!(cached_rpc_transport(1, port), Some(RpcTransport::PlainHttp));
    }

    #[test]
    fn heartbeat_reuses_transport_only_for_the_same_process_and_port() {
        for _ in 0..2 {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            rpc_transport_cache().lock().unwrap().remove(&port);
            let (sent, received) = mpsc::channel();
            thread::spawn(move || {
                for stream in listener.incoming().take(8) {
                    let mut stream = stream.unwrap();
                    stream
                        .set_read_timeout(Some(Duration::from_secs(2)))
                        .unwrap();
                    let mut first = [0_u8; 1];
                    stream.read_exact(&mut first).unwrap();
                    if sent.send(first[0]).is_err() {
                        return;
                    }
                    if first[0] == b'P' {
                        let mut request = BufReader::new(&mut stream);
                        let mut length = 0;
                        loop {
                            let mut line = String::new();
                            if request.read_line(&mut line).unwrap() == 0 || line.trim().is_empty()
                            {
                                break;
                            }
                            if let Some(value) = line.strip_prefix("Content-Length:") {
                                length = value.trim().parse().unwrap();
                            }
                        }
                        request.read_exact(&mut vec![0; length]).unwrap();
                        let body =
                            r#"{"trajectorySummaries":[{"cascadeId":"fixture","stepCount":1}]}"#;
                        write!(
                            stream,
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        )
                        .unwrap();
                    }
                }
            });

            assert!(probe_heartbeat(1, port, "test-token"));
            assert_eq!(received.recv_timeout(Duration::from_secs(2)).unwrap(), 0x16);
            assert_eq!(received.recv_timeout(Duration::from_secs(2)).unwrap(), b'P');
            assert_eq!(received.recv_timeout(Duration::from_secs(2)).unwrap(), b'P');
            assert_eq!(cached_rpc_transport(1, port), Some(RpcTransport::PlainHttp));
            assert!(probe_heartbeat(1, port, "test-token"));
            assert_eq!(received.recv_timeout(Duration::from_secs(2)).unwrap(), b'P');
            assert_eq!(received.recv_timeout(Duration::from_secs(2)).unwrap(), b'P');
            assert!(probe_heartbeat(2, port, "test-token"));
            assert_eq!(received.recv_timeout(Duration::from_secs(2)).unwrap(), 0x16);
            assert_eq!(received.recv_timeout(Duration::from_secs(2)).unwrap(), b'P');
            assert_eq!(received.recv_timeout(Duration::from_secs(2)).unwrap(), b'P');
        }
    }

    #[test]
    fn rpc_request_skips_the_plaintext_leg_once_a_port_is_known_to_speak_tls() {
        // The regression this guards: `sync` issues one RPC per session, and
        // before the transport was remembered every one of them re-attempted
        // plaintext against a TLS-only DesktopAgent, paying that leg's read
        // timeout each time.
        let (port, plaintext, tls) = serve_transport_counter();
        remember_rpc_transport(1, port, RpcTransport::Https);
        let connection = AntigravityConnection {
            pid: 1,
            port,
            csrf_token: "abcdef0123456789abcdef0123456789".to_string(),
            fingerprint: format!("pid:1:port:{port}"),
        };

        // Errors either way -- there is no real TLS server behind the counter.
        // What matters is which legs were attempted, not that they succeeded.
        let _ = rpc_request(&connection, "X", &serde_json::json!({}));
        let _ = rpc_request(&connection, "X", &serde_json::json!({}));

        assert!(
            wait_for_at_least(&tls, 1) >= 1,
            "the HTTPS leg must still be attempted"
        );
        assert_eq!(
            plaintext.load(Ordering::SeqCst),
            0,
            "a port known to speak TLS must never be re-probed in plaintext"
        );
    }

    #[test]
    fn rpc_request_remembers_a_port_that_answered_plain_http() {
        let body = br#"{"ok":true}"#.to_vec();
        let port = serve_once(body.clone(), &format!("Content-Length: {}\r\n", body.len()));
        let connection = AntigravityConnection {
            pid: 1,
            port,
            csrf_token: "abcdef0123456789abcdef0123456789".to_string(),
            fingerprint: format!("pid:1:port:{port}"),
        };

        rpc_request(&connection, "X", &serde_json::json!({})).unwrap();

        assert_eq!(
            cached_rpc_transport(connection.pid, port),
            Some(RpcTransport::PlainHttp),
            "a working plaintext port must be remembered, so the TLS leg is not tried later"
        );
    }

    #[test]
    #[cfg(not(target_os = "windows"))]
    fn https_rpc_request_tolerates_an_entered_tokio_runtime_context() {
        // Regression for #1264: the TUI usage refresh reaches this function
        // while `has_credentials`'s own runtime is mid-`block_on`, and the
        // nested `block_on` used to panic with "Cannot start a runtime from
        // within a runtime". Entering a runtime here reproduces the caller
        // side exactly; nothing listens on the port because the point is
        // that the call returns an error instead of panicking.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let connection = AntigravityConnection {
            pid: 1,
            port,
            csrf_token: "abcdef0123456789abcdef0123456789".to_string(),
            fingerprint: format!("pid:1:port:{port}"),
        };

        let error = rt
            .block_on(async {
                https_rpc_request(
                    &connection,
                    "GetUsage",
                    &serde_json::json!({}),
                    DEFAULT_RPC_TIMEOUT,
                )
            })
            .unwrap_err();

        // Asserting only the absence of "runtime" would also be satisfied by
        // the panic-catch path above, whose message ("worker thread panicked")
        // does not contain the word either -- a swallowed panic would keep this
        // test green. Pinning the connection error the request actually
        // produces means only the fixed path can pass.
        // Matched on reqwest's own predicates rather than its `Display` text:
        // that wording is an undocumented internal format a version bump can
        // reword, while a swallowed panic does not downcast to a
        // `reqwest::Error` at all, so this still separates the two paths.
        let transport = error
            .downcast_ref::<reqwest::Error>()
            .unwrap_or_else(|| panic!("the failure must be the request's own, got: {error:#}"));
        assert!(
            transport.is_connect(),
            "the request must fail connecting to the closed port, got: {error:#}"
        );
        assert_eq!(
            transport.url().and_then(|url| url.port()),
            Some(port),
            "the failure must name the closed port, got: {error:#}"
        );
    }

    /// Local Antigravity RPC listener whose answer per method a test controls.
    ///
    /// The handler receives the RPC method name and returns the JSON body to
    /// send, or `None` to close without answering — which is how a broken
    /// endpoint reaches `rpc_request` as an error without a test having to
    /// spend the 10s transport timeout to get there. Connections that do not
    /// open with a plaintext POST are the HTTPS fallback leg probing the same
    /// port; dropping them makes that leg fail immediately too.
    fn serve_rpc_methods<F>(handler: F) -> (u16, Arc<Mutex<Vec<String>>>)
    where
        F: Fn(&str) -> Option<String> + Send + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let methods = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&methods);
        thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { break };
                let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
                let mut buf = [0_u8; 4096];
                let Ok(read) = std::io::Read::read(&mut stream, &mut buf) else {
                    continue;
                };
                let request = String::from_utf8_lossy(&buf[..read]).to_string();
                if !request.starts_with("POST ") {
                    continue;
                }
                let method = request
                    .split_whitespace()
                    .nth(1)
                    .and_then(|path| path.rsplit('/').next())
                    .unwrap_or_default()
                    .to_string();
                if let Ok(mut log) = seen.lock() {
                    log.push(method.clone());
                }
                let Some(body) = handler(&method) else {
                    continue;
                };
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes());
                let _ = stream.flush();
            }
        });
        (port, methods)
    }

    /// Metadata carrying usage with no timestamp anywhere, which is the only
    /// shape that asks for the optional trajectory enrichment.
    fn metadata_needing_enrichment() -> String {
        serde_json::json!({
            "generatorMetadata": [{
                "chatModel": {
                    "responseModel": "gemini-3.7-flash",
                    "retryInfos": [{
                        "usage": {
                            "inputTokens": 10,
                            "outputTokens": 5,
                            "responseId": "response-1",
                            "messageId": "message-1"
                        }
                    }]
                }
            }]
        })
        .to_string()
    }

    fn enrichment_test_connection(port: u16) -> AntigravityConnection {
        AntigravityConnection {
            pid: 1,
            port,
            csrf_token: "abcdef0123456789abcdef0123456789".to_string(),
            fingerprint: format!("pid:1:port:{port}"),
        }
    }

    #[test]
    fn trajectory_enrichment_stops_after_a_connection_keeps_failing() {
        // The regression this guards: `sync` walks every session under its
        // exclusive cache lock, and each session whose metadata lacks usage
        // timestamps used to issue a `GetCascadeTrajectory` whose error was
        // only discarded after it returned. With metadata still answering and
        // the trajectory endpoint stalling, that is one full transport timeout
        // per session with the lock held.
        let metadata = metadata_needing_enrichment();
        let (port, seen) = serve_rpc_methods(move |method| match method {
            "GetCascadeTrajectoryGeneratorMetadata" => Some(metadata.clone()),
            _ => None,
        });
        // The transport cache outlives individual tests,
        // so pin it rather than depend on which leg a recycled port last used.
        remember_rpc_transport(1, port, RpcTransport::PlainHttp);
        let connection = enrichment_test_connection(port);
        let mut budget = TrajectoryEnrichmentBudget::new();

        const SESSIONS: usize = 5;
        for index in 0..SESSIONS {
            let summary = TrajectorySummary {
                session_id: format!("session-{index}"),
                last_modified_ms: Some(1),
                step_count: Some(1),
                connection_fingerprint: connection.fingerprint.clone(),
            };
            let artifact = try_fetch_session_artifact(&summary, &connection, &mut budget, None)
                .expect("a failed enrichment must never fail the sync")
                .expect("the session must still be written from its metadata");
            assert!(
                artifact.contents.contains(&format!("session-{index}")),
                "the metadata-derived artifact is the documented fallback: {}",
                artifact.contents
            );
        }

        let methods = seen.lock().unwrap();
        let metadata_calls = methods
            .iter()
            .filter(|method| *method == "GetCascadeTrajectoryGeneratorMetadata")
            .count();
        let trajectory_calls = methods
            .iter()
            .filter(|method| *method == "GetCascadeTrajectory")
            .count();

        assert_eq!(
            metadata_calls, SESSIONS,
            "metadata is not the optional part and must still be fetched per session"
        );
        assert_eq!(
            trajectory_calls, TRAJECTORY_ENRICHMENT_FAILURE_THRESHOLD as usize,
            "the breaker must write the connection off after \
             {TRAJECTORY_ENRICHMENT_FAILURE_THRESHOLD} consecutive failures instead of paying \
             for every one of the {SESSIONS} sessions"
        );
    }

    #[test]
    fn trajectory_enrichment_keeps_running_while_the_endpoint_answers() {
        // The breaker must not cost a healthy history its timestamps.
        let metadata = metadata_needing_enrichment();
        let trajectory = serde_json::json!({
            "trajectory": {
                "steps": [{
                    "metadata": {
                        "createdAt": "2026-08-19T06:34:26.163405500Z",
                        "modelUsage": { "responseId": "response-1", "messageId": "message-1" }
                    }
                }]
            }
        })
        .to_string();
        let (port, seen) = serve_rpc_methods(move |method| match method {
            "GetCascadeTrajectoryGeneratorMetadata" => Some(metadata.clone()),
            "GetCascadeTrajectory" => Some(trajectory.clone()),
            _ => None,
        });
        remember_rpc_transport(1, port, RpcTransport::PlainHttp);
        let connection = enrichment_test_connection(port);
        let mut budget = TrajectoryEnrichmentBudget::new();

        const SESSIONS: usize = 5;
        for index in 0..SESSIONS {
            let summary = TrajectorySummary {
                session_id: format!("session-{index}"),
                last_modified_ms: Some(1),
                step_count: Some(1),
                connection_fingerprint: connection.fingerprint.clone(),
            };
            let artifact = try_fetch_session_artifact(&summary, &connection, &mut budget, None)
                .unwrap()
                .expect("the session must be written");
            let usage: Value = artifact
                .contents
                .lines()
                .filter_map(|line| serde_json::from_str::<Value>(line).ok())
                .find(|value| value.get("type").and_then(Value::as_str) == Some("usage"))
                .expect("the artifact must carry a usage line");
            assert_eq!(
                usage.get("timestamp").and_then(Value::as_i64),
                parse_timestamp_value(&serde_json::json!("2026-08-19T06:34:26.163405500Z")),
                "an answering endpoint must keep enriching every session"
            );
        }

        let trajectory_calls = seen
            .lock()
            .unwrap()
            .iter()
            .filter(|method| *method == "GetCascadeTrajectory")
            .count();
        assert_eq!(
            trajectory_calls, SESSIONS,
            "a working endpoint must not be rate limited by the breaker"
        );
    }

    #[test]
    fn enrichment_budget_trips_only_on_consecutive_failures() {
        let mut budget = TrajectoryEnrichmentBudget::with_limits(Duration::from_secs(60), 2);

        assert!(budget.should_attempt("a"));
        budget.record_failure("a", Duration::from_millis(1));
        assert!(
            budget.should_attempt("a"),
            "one failure is indistinguishable from a session with no trajectory"
        );

        budget.record_success("a");
        budget.record_failure("a", Duration::from_millis(1));
        assert!(
            budget.should_attempt("a"),
            "an answering connection gets its full allowance back"
        );

        budget.record_failure("a", Duration::from_millis(1));
        assert!(
            !budget.should_attempt("a"),
            "two failures in a row mean the endpoint, not the session, is broken"
        );
        assert!(
            budget.should_attempt("b"),
            "the breaker is per connection, not global"
        );
    }

    #[test]
    fn enrichment_budget_stops_every_connection_once_it_is_spent() {
        // Simulated elapsed time: the real path charges what a stalled RPC
        // actually took, and no test should spend a transport timeout to prove
        // the arithmetic.
        let mut budget = TrajectoryEnrichmentBudget::with_limits(Duration::from_secs(60), 2);

        for index in 0..6 {
            let fingerprint = format!("connection-{index}");
            assert!(
                budget.should_attempt(&fingerprint),
                "a fresh connection is attempted while budget remains"
            );
            budget.record_failure(&fingerprint, Duration::from_secs(10));
        }

        assert!(
            !budget.should_attempt("connection-6"),
            "six stalled requests at the 10s transport timeout spend the whole sync budget, \
             so a seventh connection must not be attempted either"
        );
    }

    #[test]
    #[serial]
    fn rpc_request_rejects_oversized_content_length_body() {
        let _guard = EnvVarGuard::set("TOKSCALE_ANTIGRAVITY_MAX_RPC_BODY_BYTES", "1024");
        let cap = max_rpc_body_bytes();
        let port = serve_once(vec![b'a'; 32], &format!("Content-Length: {}\r\n", cap + 1));
        let connection = AntigravityConnection {
            pid: 1,
            port,
            csrf_token: "abcdef0123456789abcdef0123456789".to_string(),
            fingerprint: format!("pid:1:port:{port}"),
        };
        let err = rpc_request(&connection, "X", &serde_json::json!({})).unwrap_err();
        assert!(is_rpc_cap_error(&err), "expected cap error, got: {err:#}");
    }

    #[test]
    #[serial]
    fn read_chunked_body_rejects_oversized_accumulated_chunks() {
        let _guard = EnvVarGuard::set("TOKSCALE_ANTIGRAVITY_MAX_RPC_BODY_BYTES", "1024");
        let cap = max_rpc_body_bytes();
        let chunk_size = cap / 4 + 1;
        let mut body = Vec::new();
        for _ in 0..5 {
            body.extend_from_slice(format!("{:x}\r\n", chunk_size).as_bytes());
            body.extend(std::iter::repeat_n(b'a', chunk_size));
            body.extend_from_slice(b"\r\n");
        }
        body.extend_from_slice(b"0\r\n\r\n");
        let port = serve_once(body, "Transfer-Encoding: chunked\r\n");
        let connection = AntigravityConnection {
            pid: 1,
            port,
            csrf_token: "abcdef0123456789abcdef0123456789".to_string(),
            fingerprint: format!("pid:1:port:{port}"),
        };
        let err = rpc_request(&connection, "X", &serde_json::json!({})).unwrap_err();
        assert!(is_rpc_cap_error(&err), "expected cap error, got: {err:#}");
    }

    #[test]
    #[serial]
    fn max_rpc_body_bytes_respects_env_var() {
        let _guard = EnvVarGuard::remove("TOKSCALE_ANTIGRAVITY_MAX_RPC_BODY_BYTES");
        assert_eq!(max_rpc_body_bytes(), DEFAULT_MAX_RPC_BODY_BYTES);
        assert_eq!(DEFAULT_MAX_RPC_BODY_BYTES, 128 * 1024 * 1024);

        let _guard = EnvVarGuard::set("TOKSCALE_ANTIGRAVITY_MAX_RPC_BODY_BYTES", "65536");
        assert_eq!(max_rpc_body_bytes(), 65536);

        // Non-positive or unparseable values fall back to the default.
        let _guard = EnvVarGuard::set("TOKSCALE_ANTIGRAVITY_MAX_RPC_BODY_BYTES", "0");
        assert_eq!(max_rpc_body_bytes(), DEFAULT_MAX_RPC_BODY_BYTES);

        let _guard = EnvVarGuard::set("TOKSCALE_ANTIGRAVITY_MAX_RPC_BODY_BYTES", "invalid");
        assert_eq!(max_rpc_body_bytes(), DEFAULT_MAX_RPC_BODY_BYTES);

        // usize::MAX cannot be safely incremented by readers and must fall back.
        let _guard = EnvVarGuard::set(
            "TOKSCALE_ANTIGRAVITY_MAX_RPC_BODY_BYTES",
            &usize::MAX.to_string(),
        );
        assert_eq!(max_rpc_body_bytes(), DEFAULT_MAX_RPC_BODY_BYTES);
    }

    #[test]
    fn cap_error_detected_across_error_context_chain() {
        let root = anyhow::Error::new(RpcBodyCapError {
            length: 5000,
            cap: 1024,
        });
        let wrapped = root.context("HTTPS RPC failed for Antigravity RPC GetCascadeTrajectory");
        assert!(is_rpc_cap_error(&wrapped));
        assert_eq!(
            wrapped
                .chain()
                .find_map(|c| c.downcast_ref::<RpcBodyCapError>().copied()),
            Some(RpcBodyCapError {
                length: 5000,
                cap: 1024,
            })
        );

        // Non-cap server errors containing "exceeds" or "cap" must not be misclassified.
        let server_status_err = anyhow::anyhow!(
            "Antigravity HTTPS RPC GetCascadeTrajectory failed with status 429: Rate limit quota exceeds allowed ceiling"
        );
        assert!(!is_rpc_cap_error(&server_status_err));

        let server_cap_err = anyhow::anyhow!(
            "Antigravity HTTPS RPC GetCascadeTrajectory failed with status 400: Monthly cap reached"
        );
        assert!(!is_rpc_cap_error(&server_cap_err));
    }

    #[test]
    fn enrichment_budget_does_not_trip_breaker_on_session_failure() {
        let mut budget = TrajectoryEnrichmentBudget::with_limits(Duration::from_secs(60), 2);

        assert!(budget.should_attempt("a"));
        budget.record_session_failure(Duration::from_millis(10));
        budget.record_session_failure(Duration::from_millis(10));
        budget.record_session_failure(Duration::from_millis(10));

        assert!(
            budget.should_attempt("a"),
            "session-specific failures like cap errors must not trip the connection circuit breaker"
        );
    }

    #[test]
    #[serial]
    fn cached_artifact_has_timestamps_checks_valid_usage_timestamp() {
        let temp_dir = tempfile::tempdir().unwrap();
        let _env = TestEnvGuard::redirect_to(temp_dir.path());

        assert!(!cached_artifact_has_timestamps("nonexistent-session"));

        let session_with_null = serde_json::json!({
            "type": "usage",
            "sessionId": "null-session",
            "timestamp": null,
        })
        .to_string()
            + "\n";
        write_session_artifact("null-session", &session_with_null).unwrap();
        assert!(!cached_artifact_has_timestamps("null-session"));

        let session_with_ts = serde_json::json!({
            "type": "usage",
            "sessionId": "ts-session",
            "timestamp": 1700000000000_i64,
        })
        .to_string()
            + "\n";
        write_session_artifact("ts-session", &session_with_ts).unwrap();
        assert!(cached_artifact_has_timestamps("ts-session"));
    }

    /// Runs `f` on its own thread and returns its result, or `None` if it has
    /// not returned within `timeout`. A helper that spins forever fails the
    /// test instead of hanging the whole test binary.
    fn finishes_within<T: Send + 'static>(
        timeout: Duration,
        f: impl FnOnce() -> T + Send + 'static,
    ) -> Option<T> {
        let (tx, rx) = std::sync::mpsc::channel();
        thread::spawn(move || {
            let _ = tx.send(f());
        });
        rx.recv_timeout(timeout).ok()
    }

    #[test]
    #[serial]
    fn cached_usage_timestamps_returns_when_artifact_path_is_a_directory() {
        let temp_dir = tempfile::tempdir().unwrap();
        let _env = TestEnvGuard::redirect_to(temp_dir.path());

        // A directory at the artifact path: `File::open` succeeds on it, and
        // `BufReader::lines` then yields `Err(EISDIR)` on every call without
        // ever terminating, so skipping read errors spins forever.
        let session_id = "directory-session";
        let artifact_path = get_antigravity_sessions_dir()
            .unwrap()
            .join(format!("{}.jsonl", session_artifact_file_stem(session_id)));
        fs::create_dir_all(&artifact_path).unwrap();
        assert!(artifact_path.is_dir());

        assert!(!cached_artifact_has_timestamps(session_id));

        let timestamps = finishes_within(Duration::from_secs(3), move || {
            cached_usage_timestamps(session_id)
        })
        .expect("cached_usage_timestamps must return when the artifact path is a directory");
        assert!(timestamps.is_empty());
    }

    /// Serves `prefix`, then fails every read with the same error, the way a
    /// device or directory read keeps failing.
    struct PersistentReadError {
        prefix: std::io::Cursor<Vec<u8>>,
    }

    impl Read for PersistentReadError {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            match self.prefix.read(buf)? {
                0 => Err(std::io::Error::other("persistent read error")),
                read => Ok(read),
            }
        }
    }

    #[test]
    fn cached_artifact_usage_lines_stop_at_first_read_error() {
        let prefix = concat!(
            "{\"type\":\"usage\",\"responseId\":\"response-1\",\"timestamp\":1700000000000}\n",
            "not json\n",
            "\n",
            "{\"type\":\"model\",\"responseId\":\"response-2\"}\n",
            "{\"type\":\"usage\",\"responseId\":\"response-3\",\"timestamp\":1700000001000}\n",
        );
        let reader = BufReader::new(PersistentReadError {
            prefix: std::io::Cursor::new(prefix.as_bytes().to_vec()),
        });

        let usage = finishes_within(Duration::from_secs(3), move || {
            cached_artifact_usage_lines(reader).collect::<Vec<_>>()
        })
        .expect("reading must stop at the first persistent read error");

        let response_ids: Vec<&str> = usage
            .iter()
            .filter_map(|value| value.get("responseId").and_then(Value::as_str))
            .collect();
        assert_eq!(
            response_ids,
            ["response-1", "response-3"],
            "unparseable and non-usage lines are skipped; usage lines before the error are kept"
        );
    }

    #[test]
    #[serial]
    fn trajectory_enrichment_preserves_existing_cached_timestamps_on_failure() {
        let temp_dir = tempfile::tempdir().unwrap();
        let _env = TestEnvGuard::redirect_to(temp_dir.path());

        let session_id = "preserve-session";
        let existing_content = serde_json::json!({
            "type": "usage",
            "sessionId": session_id,
            "modelId": "gemini-3.7-flash",
            "timestamp": 1700000000000_i64,
            "input": 100,
            "output": 50,
            "cacheRead": 0,
            "cacheWrite": 0,
            "reasoning": 0,
            "responseId": "response-1",
        })
        .to_string()
            + "\n";
        let session_file = write_session_artifact(session_id, &existing_content).unwrap();
        assert!(session_file.exists());
        assert!(cached_artifact_has_timestamps(session_id));

        let metadata = metadata_needing_enrichment();
        let (port, _) = serve_rpc_methods(move |method| match method {
            "GetCascadeTrajectoryGeneratorMetadata" => Some(metadata.clone()),
            _ => None, // GetCascadeTrajectory fails
        });
        remember_rpc_transport(1, port, RpcTransport::PlainHttp);
        let connection = enrichment_test_connection(port);
        let mut budget = TrajectoryEnrichmentBudget::new();

        let summary = TrajectorySummary {
            session_id: session_id.to_string(),
            last_modified_ms: Some(1),
            step_count: Some(1),
            connection_fingerprint: connection.fingerprint.clone(),
        };

        let artifact = try_fetch_session_artifact(&summary, &connection, &mut budget, None)
            .unwrap()
            .expect("enrichment failure must still regenerate the artifact");
        let usage: Vec<Value> = artifact
            .contents
            .lines()
            .filter(|line| !line.trim().is_empty())
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .filter(|value| value.get("type").and_then(Value::as_str) == Some("usage"))
            .collect();
        assert_eq!(usage.len(), 1, "{}", artifact.contents);
        assert_eq!(usage[0]["responseId"], "response-1");
        assert_eq!(
            usage[0]["timestamp"], 1700000000000_i64,
            "the cached timestamp must survive rather than reset to null"
        );
    }

    #[test]
    #[serial]
    fn trajectory_enrichment_failure_keeps_cached_timestamps_and_admits_new_usage() {
        // Session growth under a persistent enrichment failure. The cache
        // holds r1 with an enriched timestamp; the session has since gained
        // r2, which carries its own timestamp in metadata. r1 still asks for
        // enrichment, and the trajectory is over the RPC body cap, so the
        // enrichment fails on every sync without tripping the connection
        // breaker. Freezing the whole cached artifact in that state drops r2
        // forever; regenerating from metadata alone resets r1 to null. Both
        // must come out, each exactly once, on every sync.
        let temp_dir = tempfile::tempdir().unwrap();
        let _env = TestEnvGuard::redirect_to(temp_dir.path());
        let _cap = EnvVarGuard::set("TOKSCALE_ANTIGRAVITY_MAX_RPC_BODY_BYTES", "1024");

        let session_id = "growing-session";
        let cached_content = serde_json::json!({
            "type": "usage",
            "sessionId": session_id,
            "modelId": "gemini-3.7-flash",
            "timestamp": 1700000000000_i64,
            "input": 10,
            "output": 5,
            "cacheRead": 0,
            "cacheWrite": 0,
            "reasoning": 0,
            "responseId": "response-1",
        })
        .to_string()
            + "\n";
        write_session_artifact(session_id, &cached_content).unwrap();

        let metadata = serde_json::json!({
            "generatorMetadata": [{
                "chatModel": {
                    "responseModel": "gemini-3.7-flash",
                    "retryInfos": [
                        {
                            "usage": {
                                "inputTokens": 10,
                                "outputTokens": 5,
                                "responseId": "response-1",
                                "messageId": "message-1"
                            }
                        },
                        {
                            "usage": {
                                "inputTokens": 20,
                                "outputTokens": 8,
                                "responseId": "response-2",
                                "messageId": "message-2",
                                "createdAt": 1700000100000_i64
                            }
                        }
                    ]
                }
            }]
        })
        .to_string();
        // Past the 1024-byte cap pinned above, so GetCascadeTrajectory fails
        // with RpcBodyCapError rather than a transport error.
        let oversized_trajectory = format!(
            r#"{{"trajectory":{{"steps":[],"padding":"{}"}}}}"#,
            "x".repeat(4096)
        );
        let (port, seen) = serve_rpc_methods(move |method| match method {
            "GetCascadeTrajectoryGeneratorMetadata" => Some(metadata.clone()),
            "GetCascadeTrajectory" => Some(oversized_trajectory.clone()),
            _ => None,
        });
        remember_rpc_transport(1, port, RpcTransport::PlainHttp);
        let connection = enrichment_test_connection(port);
        let mut budget = TrajectoryEnrichmentBudget::new();
        let summary = TrajectorySummary {
            session_id: session_id.to_string(),
            last_modified_ms: Some(2),
            step_count: Some(2),
            connection_fingerprint: connection.fingerprint.clone(),
        };

        for round in 1..=2 {
            let artifact = try_fetch_session_artifact(&summary, &connection, &mut budget, None)
                .unwrap()
                .unwrap_or_else(|| {
                    panic!("round {round}: a grown session must still produce an artifact")
                });
            let usage: Vec<(Option<String>, Option<i64>)> = artifact
                .contents
                .lines()
                .filter(|line| !line.trim().is_empty())
                .map(|line| serde_json::from_str::<Value>(line).unwrap())
                .filter(|value| value.get("type").and_then(Value::as_str) == Some("usage"))
                .map(|value| {
                    (
                        value
                            .get("responseId")
                            .and_then(Value::as_str)
                            .map(str::to_string),
                        value.get("timestamp").and_then(Value::as_i64),
                    )
                })
                .collect();
            assert_eq!(
                usage,
                vec![
                    (Some("response-1".to_string()), Some(1700000000000)),
                    (Some("response-2".to_string()), Some(1700000100000)),
                ],
                "round {round}: r1 keeps its cached timestamp, r2 keeps its own, no duplicates"
            );
            // `sync` writes the artifact back, so the next round reads this one.
            write_session_artifact(session_id, &artifact.contents).unwrap();
        }

        let seen = seen.lock().unwrap();
        assert_eq!(
            seen.iter()
                .filter(|method| *method == "GetCascadeTrajectory")
                .count(),
            2,
            "a cap error must not trip the breaker, so every sync retries enrichment"
        );
    }

    #[test]
    #[serial]
    fn trajectory_enrichment_failure_keeps_cached_timestamp_for_message_only_usage() {
        // Usage that metadata identifies only by messageId (the #1151 shape
        // `standalone_usage_falls_back_to_matching_message_id` supports) is
        // enriched through the trajectory's `message:<id>` key. The cached
        // artifact has to carry that id too, or the timestamp recovered on
        // an earlier sync cannot be keyed back to the usage when enrichment
        // later fails, and the row silently resets to null.
        let temp_dir = tempfile::tempdir().unwrap();
        let _env = TestEnvGuard::redirect_to(temp_dir.path());
        let _cap = EnvVarGuard::set("TOKSCALE_ANTIGRAVITY_MAX_RPC_BODY_BYTES", "1024");

        let session_id = "message-only-session";
        let metadata = serde_json::json!({
            "generatorMetadata": [{
                "chatModel": {
                    "responseModel": "gemini-3.7-flash",
                    "retryInfos": [{
                        "usage": {
                            "inputTokens": 10,
                            "outputTokens": 5,
                            "messageId": "message-1"
                        }
                    }]
                }
            }]
        })
        .to_string();
        let trajectory = serde_json::json!({
            "trajectory": {
                "steps": [{
                    "metadata": {
                        "createdAt": 1700000000000_i64,
                        "modelUsage": {
                            "responseId": "response-1",
                            "messageId": "message-1"
                        }
                    }
                }]
            }
        })
        .to_string();
        // Past the 1024-byte cap pinned above: RpcBodyCapError, no breaker.
        let oversized_trajectory = format!(
            r#"{{"trajectory":{{"steps":[],"padding":"{}"}}}}"#,
            "x".repeat(4096)
        );
        let trajectory_over_cap = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&trajectory_over_cap);
        let (port, _seen) = serve_rpc_methods(move |method| match method {
            "GetCascadeTrajectoryGeneratorMetadata" => Some(metadata.clone()),
            "GetCascadeTrajectory" if flag.load(Ordering::SeqCst) => {
                Some(oversized_trajectory.clone())
            }
            "GetCascadeTrajectory" => Some(trajectory.clone()),
            _ => None,
        });
        remember_rpc_transport(1, port, RpcTransport::PlainHttp);
        let connection = enrichment_test_connection(port);
        let mut budget = TrajectoryEnrichmentBudget::new();
        let summary = TrajectorySummary {
            session_id: session_id.to_string(),
            last_modified_ms: Some(1),
            step_count: Some(1),
            connection_fingerprint: connection.fingerprint.clone(),
        };
        let usage_rows = |artifact: &SessionArtifact| -> Vec<Value> {
            artifact
                .contents
                .lines()
                .filter(|line| !line.trim().is_empty())
                .map(|line| serde_json::from_str::<Value>(line).unwrap())
                .filter(|value| value.get("type").and_then(Value::as_str) == Some("usage"))
                .collect()
        };

        // Round 1: enrichment succeeds and the usage is timestamped through
        // its messageId. `sync` writes that artifact back.
        let artifact = try_fetch_session_artifact(&summary, &connection, &mut budget, None)
            .unwrap()
            .expect("round 1 must produce an artifact");
        let usage = usage_rows(&artifact);
        assert_eq!(usage.len(), 1, "round 1: {}", artifact.contents);
        assert_eq!(usage[0]["timestamp"], 1700000000000_i64, "round 1");
        write_session_artifact(session_id, &artifact.contents).unwrap();
        assert!(cached_artifact_has_timestamps(session_id));

        // Round 2: the trajectory has grown past the cap, so enrichment
        // fails; the timestamp recovered last time must survive.
        trajectory_over_cap.store(true, Ordering::SeqCst);
        let artifact = try_fetch_session_artifact(&summary, &connection, &mut budget, None)
            .unwrap()
            .expect("round 2 must still regenerate the artifact");
        let usage = usage_rows(&artifact);
        assert_eq!(usage.len(), 1, "round 2: {}", artifact.contents);
        assert_eq!(
            usage[0]["timestamp"], 1700000000000_i64,
            "round 2: the cached timestamp must survive an enrichment failure: {}",
            artifact.contents
        );

        // What makes that recoverable: the artifact line carries the
        // messageId, so the cache keys the timestamp the way the trajectory
        // enrichment does.
        assert_eq!(usage[0]["messageId"], "message-1");
        assert_eq!(usage[0]["responseId"], Value::Null);
        assert_eq!(
            cached_usage_timestamps(session_id).get("message:message-1"),
            Some(&1700000000000),
            "the cached artifact must key the timestamp by messageId"
        );
    }

    #[test]
    fn identity_probe_request_decodes_chunked_antigravity_response() {
        let json = r#"{"trajectorySummaries":{"session-1":{"cascadeId":"session-1"}}}"#;
        let mut body = Vec::new();
        body.extend_from_slice(format!("{:x}\r\n", json.len()).as_bytes());
        body.extend_from_slice(json.as_bytes());
        body.extend_from_slice(b"\r\n0\r\n\r\n");

        let port = serve_once(body, "Transfer-Encoding: chunked\r\n");
        let response = identity_probe_request(
            port,
            "abcdef0123456789abcdef0123456789",
            "GetAllCascadeTrajectories",
        )
        .unwrap();

        assert!(response_contains_antigravity_marker(&response));
    }

    #[test]
    fn identity_probe_request_uses_probe_cap_for_large_bodies() {
        let prefix = r#"{"trajectorySummaries":{"session-1":{"cascadeId":"session-1"}}}"#;
        let mut content_length_body = prefix.as_bytes().to_vec();
        content_length_body.resize(MAX_IDENTITY_PROBE_BYTES + 1, b'a');
        let content_length_port = serve_once(
            content_length_body,
            &format!("Content-Length: {}\r\n", MAX_IDENTITY_PROBE_BYTES + 1),
        );
        let content_length_response = identity_probe_request(
            content_length_port,
            "abcdef0123456789abcdef0123456789",
            "GetAllCascadeTrajectories",
        )
        .unwrap();
        assert_eq!(content_length_response.len(), MAX_IDENTITY_PROBE_BYTES);
        assert!(response_contains_antigravity_marker(
            &content_length_response
        ));

        let chunk_size = MAX_IDENTITY_PROBE_BYTES + 1;
        let mut chunked_body = Vec::new();
        chunked_body.extend_from_slice(format!("{:x}\r\n", chunk_size).as_bytes());
        chunked_body.extend_from_slice(prefix.as_bytes());
        chunked_body.extend(std::iter::repeat_n(b'a', chunk_size - prefix.len()));
        chunked_body.extend_from_slice(b"\r\n0\r\n\r\n");
        let chunked_port = serve_once(chunked_body, "Transfer-Encoding: chunked\r\n");
        let chunked_response = identity_probe_request(
            chunked_port,
            "abcdef0123456789abcdef0123456789",
            "GetAllCascadeTrajectories",
        )
        .unwrap();
        assert_eq!(chunked_response.len(), MAX_IDENTITY_PROBE_BYTES);
        assert!(response_contains_antigravity_marker(&chunked_response));
    }

    #[test]
    fn identity_probe_request_prefers_chunked_over_content_length() {
        let json = r#"{"trajectorySummaries":{"session-1":{"cascadeId":"session-1"}}}"#;
        let mut body = Vec::new();
        body.extend_from_slice(format!("{:x}\r\n", json.len()).as_bytes());
        body.extend_from_slice(json.as_bytes());
        body.extend_from_slice(b"\r\n0\r\n\r\n");

        let port = serve_once(body, "Transfer-Encoding: chunked\r\nContent-Length: 1\r\n");
        let response = identity_probe_request(
            port,
            "abcdef0123456789abcdef0123456789",
            "GetAllCascadeTrajectories",
        )
        .unwrap();

        assert!(response_contains_antigravity_marker(&response));
    }

    #[test]
    fn contains_antigravity_marker_accepts_known_keys() {
        let v: Value = serde_json::json!({
            "trajectorySummaries": [{"cascadeId": "abc"}]
        });
        assert!(contains_antigravity_marker(&v));

        let nested: Value = serde_json::json!({
            "data": {"serverInfo": {"name": "x"}}
        });
        assert!(contains_antigravity_marker(&nested));
    }

    #[test]
    fn contains_antigravity_marker_rejects_html_and_arbitrary_json() {
        assert!(!response_contains_antigravity_marker(
            "<html><body>not json"
        ));
        assert!(!response_contains_antigravity_marker(r#"{"foo":"bar"}"#));
        assert!(!response_contains_antigravity_marker(r#"[]"#));
    }

    #[test]
    fn response_contains_antigravity_marker_accepts_real_shape() {
        let body = r#"{"trajectorySummaries":[{"cascadeId":"sess-1","stepCount":3}]}"#;
        assert!(response_contains_antigravity_marker(body));
    }

    #[test]
    #[serial]
    fn load_antigravity_manifest_rejects_newer_version() {
        let temp_dir = tempfile::tempdir().unwrap();
        let _env = TestEnvGuard::redirect_to(temp_dir.path());

        ensure_config_dir().unwrap();
        let cache_dir = get_antigravity_cache_dir().unwrap();
        std::fs::create_dir_all(&cache_dir).unwrap();
        let manifest_path = get_antigravity_manifest_path().unwrap();
        std::fs::write(
            &manifest_path,
            r#"{"version":2,"syncedAt":null,"connections":[],"sessions":[]}"#,
        )
        .unwrap();

        let err = load_antigravity_manifest().unwrap_err();
        assert!(err.to_string().contains("newer tokscale version"));
    }

    #[test]
    #[serial]
    fn load_antigravity_manifest_treats_older_version_as_fresh_start() {
        let temp_dir = tempfile::tempdir().unwrap();
        let _env = TestEnvGuard::redirect_to(temp_dir.path());

        ensure_config_dir().unwrap();
        let cache_dir = get_antigravity_cache_dir().unwrap();
        std::fs::create_dir_all(&cache_dir).unwrap();
        let manifest_path = get_antigravity_manifest_path().unwrap();
        std::fs::write(
            &manifest_path,
            r#"{"version":0,"syncedAt":null,"connections":[],"sessions":[]}"#,
        )
        .unwrap();

        let manifest = load_antigravity_manifest().unwrap();
        assert_eq!(manifest.version, ANTIGRAVITY_MANIFEST_VERSION);
        assert!(manifest.sessions.is_empty());
    }

    #[test]
    #[serial]
    fn load_antigravity_manifest_recovers_from_corrupted_json() {
        let temp_dir = tempfile::tempdir().unwrap();
        let _env = TestEnvGuard::redirect_to(temp_dir.path());

        ensure_config_dir().unwrap();
        let cache_dir = get_antigravity_cache_dir().unwrap();
        std::fs::create_dir_all(&cache_dir).unwrap();
        let manifest_path = get_antigravity_manifest_path().unwrap();
        std::fs::write(&manifest_path, "{ this is not valid json").unwrap();

        let manifest = load_antigravity_manifest().unwrap();
        assert_eq!(manifest.version, ANTIGRAVITY_MANIFEST_VERSION);
        assert!(manifest.sessions.is_empty());

        let parent = manifest_path.parent().unwrap();
        let backups: Vec<_> = std::fs::read_dir(parent)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with("manifest.json.corrupt-")
            })
            .collect();
        assert_eq!(backups.len(), 1, "expected one backup file");
    }

    /// Regression (#1010): a lock file exists before it means anything. The
    /// old protocol created it, then wrote the pid on the next line, so a
    /// contender arriving in that window read an empty file, concluded nobody
    /// owned it, and unlinked a lock a live process had just taken. Ownership
    /// has to come from the OS, not from the bytes in the file.
    #[test]
    #[serial]
    fn sync_lock_guard_refuses_a_held_lock_that_has_no_pid_written_yet() {
        use fs2::FileExt;

        let temp_dir = tempfile::tempdir().unwrap();
        let cache_dir = temp_dir.path().to_path_buf();
        let lock_path = cache_dir.join("sync.lock");

        let holder = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)
            .unwrap();
        holder.try_lock_exclusive().unwrap();

        let err = SyncLockGuard::acquire(&cache_dir).unwrap_err();
        assert!(
            err.to_string().contains("already exists"),
            "a held lock must never be evicted, got: {err:#}"
        );

        FileExt::unlock(&holder).unwrap();
    }

    /// A second sync must be refused for as long as the first guard lives,
    /// and must succeed once it is dropped. This is the property the lock
    /// exists for; the previous protocol could only approximate it by probing
    /// a recorded pid.
    #[test]
    #[serial]
    fn sync_lock_guard_excludes_a_second_sync_until_the_first_is_dropped() {
        let temp_dir = tempfile::tempdir().unwrap();
        let cache_dir = temp_dir.path().to_path_buf();

        let guard = SyncLockGuard::acquire(&cache_dir).unwrap();
        let err = SyncLockGuard::acquire(&cache_dir).unwrap_err();
        assert!(err.to_string().contains("in progress"), "got: {err:#}");

        drop(guard);
        SyncLockGuard::acquire(&cache_dir)
            .expect("the lock must be free once the guard is dropped");
    }

    /// A contender must take the companion lock before publishing the legacy
    /// PID path. When it loses, no visible record is left behind.
    #[test]
    #[serial]
    fn sync_lock_guard_losing_contender_leaves_no_orphan_after_release() {
        let temp_dir = tempfile::tempdir().unwrap();
        let cache_dir = temp_dir.path().to_path_buf();
        let lock_path = cache_dir.join("sync.lock");

        let owner = SyncLockGuard::acquire(&cache_dir).unwrap();
        let err = SyncLockGuard::acquire(&cache_dir).unwrap_err();
        assert!(err.to_string().contains("in progress"));
        assert!(lock_path.exists(), "only the owner's record is visible");

        drop(owner);
        assert!(!lock_path.exists(), "owner release removes its record");
        let successor = SyncLockGuard::acquire(&cache_dir).unwrap();
        drop(successor);
        assert!(!lock_path.exists(), "no contender record is stranded");
    }

    #[test]
    #[serial]
    fn sync_lock_guard_acquires_when_no_lock_present() {
        let temp_dir = tempfile::tempdir().unwrap();
        let cache_dir = temp_dir.path().to_path_buf();
        let lock_path = cache_dir.join("sync.lock");
        {
            let _guard = SyncLockGuard::acquire(&cache_dir).unwrap();
            assert!(lock_path.exists());
        }
        assert!(!lock_path.exists(), "normal release removes its own lock");
    }

    /// Existing lock paths are not reclaimed: a legacy process can replace
    /// them between observation and deletion.
    #[test]
    #[serial]
    fn sync_lock_guard_refuses_to_reclaim_a_stale_lock_file() {
        let temp_dir = tempfile::tempdir().unwrap();
        let cache_dir = temp_dir.path().to_path_buf();
        let lock_path = cache_dir.join("sync.lock");
        std::fs::write(&lock_path, "999999 1776000000").unwrap();

        let err = SyncLockGuard::acquire(&cache_dir).unwrap_err();
        assert!(err.to_string().contains("already exists"));
        assert!(lock_path.exists());
    }

    #[test]
    fn existing_sync_lock_error_names_the_exact_stale_lock_path() {
        let temp_dir = tempfile::tempdir().unwrap();
        let lock_path = temp_dir.path().join("sync.lock");
        std::fs::write(&lock_path, "999999 1\n").unwrap();

        let err = existing_sync_lock_error(&lock_path).to_string();
        let quoted_path = format!("'{}'", lock_path.display());
        assert!(err.contains(&quoted_path));
        assert!(err.contains("Confirm no tokscale Antigravity sync is running"));
        assert!(err.contains("remove"));
    }

    /// During a rolling upgrade an older binary still uses `sync.lock` as a
    /// PID-file lock. The new OS lock is not evidence that the old owner has
    /// stopped, so its live record must prevent takeover.
    #[test]
    #[serial]
    fn sync_lock_guard_preserves_a_live_legacy_pid_lock() {
        let temp_dir = tempfile::tempdir().unwrap();
        let cache_dir = temp_dir.path().to_path_buf();
        let lock_path = cache_dir.join("sync.lock");
        std::fs::write(&lock_path, format!("{} 1\n", std::process::id())).unwrap();

        let err = SyncLockGuard::acquire(&cache_dir).unwrap_err();
        assert!(
            err.to_string()
                .contains("Another tokscale Antigravity sync may be in progress"),
            "a live legacy owner must be preserved, got: {err:#}"
        );
        assert_eq!(
            read_sync_lock(&lock_path).map(|(pid, _)| pid),
            Some(std::process::id()),
            "the new binary must not overwrite the legacy owner's record"
        );
    }

    /// An old binary's create-new acquisition must recognize a live new
    /// owner, then leave its inode alone.
    #[test]
    #[serial]
    fn sync_lock_guard_remains_readable_to_the_legacy_protocol() {
        let temp_dir = tempfile::tempdir().unwrap();
        let cache_dir = temp_dir.path().to_path_buf();
        let lock_path = cache_dir.join("sync.lock");
        let guard = SyncLockGuard::acquire(&cache_dir).unwrap();

        let legacy_open = std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&lock_path)
            .unwrap_err();
        assert_eq!(legacy_open.kind(), std::io::ErrorKind::AlreadyExists);
        let (pid, _) = read_sync_lock(&lock_path).expect("legacy PID record");
        assert_eq!(pid, std::process::id());
        assert!(pid_is_alive(pid), "legacy sync would preserve a live owner");
        assert!(
            lock_path.exists(),
            "legacy sync must not unlink the live inode"
        );
        drop(guard);
    }

    #[test]
    fn publish_lock_never_exposes_an_empty_inode_to_legacy_acquire() {
        let temp_dir = tempfile::tempdir().unwrap();
        let lock_path = temp_dir.path().join("sync.lock");

        publish_legacy_readable_lock(&lock_path).unwrap();
        let legacy_open = std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&lock_path)
            .unwrap_err();
        assert_eq!(legacy_open.kind(), std::io::ErrorKind::AlreadyExists);
        let (pid, timestamp) = read_sync_lock(&lock_path).expect("complete legacy record");
        assert_eq!(pid, std::process::id());
        assert!(timestamp > 0);
    }

    /// An old binary creates its PID-file before writing the record. It may be
    /// paused in that exact interval and holds no OS lock, so new code must
    /// still fail closed rather than unlink its pending inode.
    #[test]
    fn sync_lock_guard_refuses_an_empty_legacy_inode_without_an_os_lock() {
        let temp_dir = tempfile::tempdir().unwrap();
        let cache_dir = temp_dir.path();
        let lock_path = cache_dir.join("sync.lock");
        std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&lock_path)
            .unwrap();

        let err = SyncLockGuard::acquire(cache_dir).unwrap_err();
        assert!(err.to_string().contains("already exists"));
        assert!(lock_path.exists(), "the pending legacy inode must survive");
    }

    /// `purge-cache` must use a lock outside the cache directory. Otherwise
    /// it can unlink a sync's held `sync.lock` inode and let another sync lock
    /// a new file at the same path.
    #[test]
    #[serial]
    fn purge_cache_refuses_while_sync_holds_the_parent_lock() {
        let temp_dir = tempfile::tempdir().unwrap();
        let _env = TestEnvGuard::redirect_to(temp_dir.path());
        let cache_dir = get_antigravity_cache_dir().unwrap();
        std::fs::create_dir_all(&cache_dir).unwrap();
        std::fs::write(cache_dir.join("manifest.json"), "{}").unwrap();

        let sync = SyncLockGuard::acquire(&cache_dir).unwrap();
        let err = run_antigravity_purge_cache().unwrap_err();
        assert!(
            err.to_string()
                .contains("Another tokscale Antigravity cache operation is in progress"),
            "purge must not unlink an active sync lock, got: {err:#}"
        );
        assert!(cache_dir.join("sync.lock").exists());
        assert!(cache_dir.join("manifest.json").exists());
        drop(sync);
    }

    #[test]
    #[serial]
    fn purge_cache_refuses_a_live_legacy_pid_lock() {
        let temp_dir = tempfile::tempdir().unwrap();
        let _env = TestEnvGuard::redirect_to(temp_dir.path());
        let cache_dir = get_antigravity_cache_dir().unwrap();
        std::fs::create_dir_all(&cache_dir).unwrap();
        std::fs::write(cache_dir.join("manifest.json"), "{}").unwrap();
        std::fs::write(
            cache_dir.join("sync.lock"),
            format!("{} 1\n", std::process::id()),
        )
        .unwrap();

        let err = run_antigravity_purge_cache().unwrap_err();
        assert!(
            err.to_string()
                .contains("Another tokscale Antigravity sync may be in progress"),
            "purge must preserve a live legacy sync, got: {err:#}"
        );
        assert!(cache_dir.join("manifest.json").exists());
        assert!(cache_dir.join("sync.lock").exists());
    }

    /// The Windows fallback is compiled out on this host, but the argument
    /// vector is not: `windows_curl_rpc_args` is built on every target under
    /// `cfg(test)` so the two rules that make it safe are actually checked.
    #[test]
    fn windows_curl_rpc_args_ignore_curlrc_and_every_proxy() {
        let url = "https://127.0.0.1:4321/exa.language_server_pb.LanguageServerService/GetUsage";
        let args = windows_curl_rpc_args(url);

        // curl only honors `-q` in the first position; anywhere later and the
        // user's curlrc has already been applied by the time it is parsed.
        assert_eq!(
            args.first().copied(),
            Some("-q"),
            "-q must be the first argument, got: {args:?}"
        );

        // The loopback RPC carries the CSRF token, so it must never be routed
        // through HTTPS_PROXY / ALL_PROXY / a curlrc proxy directive.
        let noproxy = args
            .iter()
            .position(|arg| *arg == "--noproxy")
            .expect("--noproxy is missing from the curl.exe fallback arguments");
        assert_eq!(
            args.get(noproxy + 1).copied(),
            Some("*"),
            "--noproxy must bypass every host, got: {args:?}"
        );

        // The hardening must not have displaced the rest of the invocation:
        // the config (and with it the CSRF header and the body) still arrives
        // on stdin, the timeout is still set, and the status code is still
        // appended to the response.
        let config = args
            .iter()
            .position(|arg| *arg == "-K")
            .expect("-K is missing from the curl.exe fallback arguments");
        assert_eq!(args.get(config + 1).copied(), Some("-"));
        let max_time = args
            .iter()
            .position(|arg| *arg == "--max-time")
            .expect("--max-time is missing from the curl.exe fallback arguments");
        assert_eq!(args.get(max_time + 1).copied(), Some("10"));
        assert!(args.contains(&"\\n%{http_code}"), "{args:?}");
        assert!(args.contains(&url), "{args:?}");
    }

    /// The Windows fallback itself is compiled out on this host, but the two
    /// readers that give it its memory bound are not: both are built on every
    /// target under `cfg(test)`, so the properties that matter are checked
    /// here instead of only by the Windows CI job.
    #[test]
    fn curl_stdout_cap_stops_the_read_instead_of_measuring_the_result() {
        // `io::repeat` never ends. Anything that buffered the response first
        // and compared its length afterwards would run until it exhausted
        // memory; stopping at the ceiling is the only way this returns at all.
        let body = read_curl_stdout_with_cap(std::io::repeat(b'x'), 64).unwrap();
        assert_eq!(
            body.len(),
            65,
            "the read must stop one byte past the cap, not at whatever the writer sends"
        );
        assert!(
            body.len() > 64,
            "that extra byte is what the caller tests to reject an over-cap response"
        );
    }

    #[test]
    fn curl_stdout_exactly_at_the_cap_survives_intact() {
        // The headroom byte must not turn a response that merely fills the cap
        // into a rejected one.
        let source = vec![b'x'; 64];
        let body = read_curl_stdout_with_cap(source.as_slice(), 64).unwrap();
        assert_eq!(
            body, source,
            "a response at the cap is passed through whole"
        );
        assert!(body.len() <= 64, "and is not seen as over the cap");
    }

    #[test]
    fn curl_stderr_keeps_a_prefix_but_still_consumes_everything() {
        let mut source = std::io::Cursor::new(vec![b'e'; 4096]);
        let kept = drain_curl_stderr_with_cap(&mut source, 128);
        assert_eq!(
            kept.len(),
            128,
            "only the prefix is buffered for diagnostics"
        );
        assert_eq!(
            source.position(),
            4096,
            "the remainder is still consumed; bytes left in the pipe are what block the child"
        );
    }

    /// Virtual clock for the implicit sync deadline tests.
    ///
    /// The deadline is wall-clock state the test cannot steer. A loaded
    /// runner that preempts the test thread used to let a small budget expire
    /// before the first RPC was even issued, which is how
    /// `implicit_sync_deadline_bounds_stalled_metadata_and_reports_partial_cache`
    /// failed on Windows CI while the production path was healthy. Time here
    /// advances per reading instead of with the wall clock, so "the budget ran
    /// out during the metadata RPC" is an ordering fact rather than a race.
    const DEADLINE_TEST_BUDGET: Duration = Duration::from_secs(5);
    /// What is left of the budget when the metadata RPC is issued, which is
    /// also what the stalled socket below really costs: the deadline hands
    /// exactly this to the transport as its connect and read timeout.
    const DEADLINE_TEST_METADATA_REMAINING: Duration = Duration::from_millis(300);
    /// Deadline readings in the order the sync takes them: the `SyncDeadline`
    /// constructor, the list RPC, the stalled metadata RPC, and that RPC's
    /// HTTPS fallback. A reading past the end stays expired.
    const DEADLINE_TEST_SCHEDULE: [Duration; 4] = [
        Duration::ZERO,
        Duration::ZERO,
        DEADLINE_TEST_BUDGET.saturating_sub(DEADLINE_TEST_METADATA_REMAINING),
        DEADLINE_TEST_BUDGET,
    ];
    /// Only ever reached by a sync that stopped bounding the stalled socket;
    /// without it such a regression hangs the whole test binary instead of
    /// failing this one test. A 30x margin over what the deadline allows the
    /// stalled RPC is far too loose for a slow runner to trip, and still
    /// nowhere near the 10s a transport timeout would cost if a regression
    /// stopped handing the remaining budget to the transport.
    const DEADLINE_TEST_WATCHDOG: Duration = DEADLINE_TEST_METADATA_REMAINING.saturating_mul(30);

    static DEADLINE_TEST_CLOCK_START: OnceLock<Instant> = OnceLock::new();
    static DEADLINE_TEST_CLOCK_READS: AtomicUsize = AtomicUsize::new(0);

    fn deadline_test_clock() -> Instant {
        let start = *DEADLINE_TEST_CLOCK_START.get_or_init(Instant::now);
        let reading = DEADLINE_TEST_CLOCK_READS.fetch_add(1, Ordering::SeqCst);
        start + DEADLINE_TEST_SCHEDULE[reading.min(DEADLINE_TEST_SCHEDULE.len() - 1)]
    }

    /// Wait for the server thread to have logged `target` methods.
    ///
    /// The client closes a stalled request as soon as its own deadline fires,
    /// so on a loaded runner the server can still be between `accept` and its
    /// log when the sync returns. The request bytes are already in the
    /// server's receive buffer by then — a close with nothing left unread
    /// sends FIN, not RST — so this only waits for the logging thread to be
    /// scheduled rather than for anything that can be lost.
    fn wait_for_logged_methods(seen: &Mutex<Vec<String>>, target: usize) -> Vec<String> {
        for _ in 0..500 {
            let methods = seen.lock().unwrap().clone();
            if methods.len() >= target {
                return methods;
            }
            thread::sleep(Duration::from_millis(20));
        }
        seen.lock().unwrap().clone()
    }

    #[test]
    #[serial]
    fn implicit_sync_deadline_bounds_stalled_metadata_and_reports_partial_cache() {
        let temp_dir = tempfile::tempdir().unwrap();
        let _guard = TestEnvGuard::redirect_to(temp_dir.path());
        DEADLINE_TEST_CLOCK_READS.store(0, Ordering::SeqCst);
        let summaries = serde_json::json!({
            "cascadeTrajectories": [{
                "cascadeId": "stalled-session",
                "lastModifiedTime": 1,
                "stepCount": 1
            }]
        })
        .to_string();
        let (release_metadata_tx, release_metadata_rx) = mpsc::channel::<()>();
        let (port, seen) = serve_rpc_methods(move |method| match method {
            "GetAllCascadeTrajectories" => Some(summaries.clone()),
            "GetCascadeTrajectoryGeneratorMetadata" => {
                // Stalled rather than refused: the request is never answered
                // and the socket stays open until the test has its result, so
                // only the client-side deadline can end this RPC.
                let _ = release_metadata_rx.recv();
                None
            }
            _ => None,
        });
        remember_rpc_transport(1, port, RpcTransport::PlainHttp);
        let connection = enrichment_test_connection(port);
        let deadline = SyncDeadline::with_clock(DEADLINE_TEST_BUDGET, deadline_test_clock);

        let (outcome_tx, outcome_rx) = mpsc::sync_channel(1);
        let outcome = thread::scope(|scope| {
            scope.spawn(move || {
                let _ = outcome_tx.send(sync_antigravity_cache_impl_with_deadline(
                    &[connection],
                    false,
                    Some(deadline),
                ));
            });
            let outcome = outcome_rx.recv_timeout(DEADLINE_TEST_WATCHDOG);
            // Release the server before anything can panic, so the scope can
            // always join its sync thread. Dropping the sender rather than
            // sending once also unblocks a second handler call, which is what
            // a regression that retries the stalled RPC would make.
            drop(release_metadata_tx);
            outcome.expect("the sync must return while the metadata RPC is still stalled")
        })
        .expect("a recoverable RPC timeout must preserve and persist the cache");

        let partial_error = outcome
            .partial_error
            .as_ref()
            .expect("an expired deadline must be reported as a partial sync");
        // Formatted with `{:#}` so the whole chain is searched: the bail
        // currently happens before the HTTPS leg adds its context, and a
        // refactor that wraps it must not silently pass this assertion.
        assert!(
            format!("{partial_error:#}").contains("Antigravity implicit sync deadline expired"),
            "the stalled metadata RPC must be what spends the shared deadline, got: {partial_error:#}"
        );
        assert_eq!(outcome.synced_sessions, 0);
        assert_eq!(outcome.failed_sessions, 1);
        assert_eq!(
            wait_for_logged_methods(&seen, 2),
            [
                "GetAllCascadeTrajectories",
                "GetCascadeTrajectoryGeneratorMetadata"
            ],
            "the budget must survive the list RPC and be spent on the metadata stall"
        );
        assert_eq!(
            DEADLINE_TEST_CLOCK_READS.load(Ordering::SeqCst),
            DEADLINE_TEST_SCHEDULE.len(),
            "the schedule above describes every deadline reading this sync takes; update it when the sync changes which RPCs it bounds"
        );
        assert!(
            get_antigravity_manifest_path().unwrap().exists(),
            "a partial sync must still persist the cache manifest"
        );
    }

    #[test]
    fn sync_deadline_clamps_each_rpc_to_what_is_left_of_the_budget() {
        // What the stalled-metadata test above cannot observe without timing
        // the run: a long budget never extends a single RPC past the
        // transport timeout, a short remainder shortens it, and an exhausted
        // budget refuses the next RPC outright.
        static CLAMP_CLOCK_START: OnceLock<Instant> = OnceLock::new();
        static CLAMP_CLOCK_ELAPSED_MS: AtomicUsize = AtomicUsize::new(0);

        fn clamp_test_clock() -> Instant {
            *CLAMP_CLOCK_START.get_or_init(Instant::now)
                + Duration::from_millis(CLAMP_CLOCK_ELAPSED_MS.load(Ordering::SeqCst) as u64)
        }

        let budget = DEFAULT_RPC_TIMEOUT * 3;
        CLAMP_CLOCK_ELAPSED_MS.store(0, Ordering::SeqCst);
        let deadline = SyncDeadline::with_clock(budget, clamp_test_clock);
        assert_eq!(
            deadline.remaining_timeout().unwrap(),
            DEFAULT_RPC_TIMEOUT,
            "a budget larger than the transport timeout must not lengthen one RPC"
        );

        CLAMP_CLOCK_ELAPSED_MS.store(
            (budget - Duration::from_millis(250)).as_millis() as usize,
            Ordering::SeqCst,
        );
        assert_eq!(
            deadline.remaining_timeout().unwrap(),
            Duration::from_millis(250),
            "what is left of the budget must bound the next RPC"
        );

        CLAMP_CLOCK_ELAPSED_MS.store(budget.as_millis() as usize, Ordering::SeqCst);
        let expired = deadline
            .remaining_timeout()
            .expect_err("an exhausted budget must refuse the next RPC");
        assert!(
            expired
                .to_string()
                .contains("Antigravity implicit sync deadline expired"),
            "the refusal must name the deadline, got: {expired:#}"
        );
    }

    #[test]
    #[serial]
    fn sync_antigravity_cache_non_explicit_short_circuits_without_connections() {
        let temp_dir = tempfile::tempdir().unwrap();
        let _guard = TestEnvGuard::redirect_to(temp_dir.path());

        let result = sync_antigravity_cache_with_connections(&[], false);
        assert!(!result.synced);
        assert_eq!(result.sessions, 0);
        assert_eq!(result.connections, 0);
        assert!(result.error.is_none());
    }

    #[test]
    #[serial]
    fn explicit_sync_without_connections_preserves_the_manifest() {
        let temp_dir = tempfile::tempdir().unwrap();
        let _guard = TestEnvGuard::redirect_to(temp_dir.path());
        fs::create_dir_all(get_antigravity_cache_dir().unwrap()).unwrap();
        save_antigravity_manifest(&AntigravityManifest {
            version: ANTIGRAVITY_MANIFEST_VERSION,
            synced_at: Some("2026-01-01T00:00:00Z".to_owned()),
            connections: Vec::new(),
            sessions: Vec::new(),
        })
        .unwrap();
        let path = get_antigravity_manifest_path().unwrap();
        let previous = fs::read(&path).unwrap();

        let result = sync_antigravity_cache_with_connections(&[], true);

        assert_eq!(fs::read(&path).unwrap(), previous);
        assert!(!result.synced);
        assert_eq!(result.connections, 0);
        assert!(result.error.is_none());
    }

    #[test]
    #[serial]
    fn has_antigravity_cache_detects_empty_and_populated_states() {
        let temp_dir = tempfile::tempdir().unwrap();
        let _guard = TestEnvGuard::redirect_to(temp_dir.path());

        assert!(!has_antigravity_cache());

        let sessions_dir = get_antigravity_sessions_dir().unwrap();
        fs::create_dir_all(&sessions_dir).unwrap();
        assert!(!has_antigravity_cache());

        let dummy_file = sessions_dir.join("test-session.jsonl");
        fs::write(&dummy_file, "{\"type\":\"session_meta\"}\n").unwrap();
        assert!(has_antigravity_cache());
    }
}

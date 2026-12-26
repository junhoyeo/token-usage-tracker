//! Parallel file scanner for session directories
//!
//! Uses walkdir with rayon for parallel directory traversal.

use rayon::prelude::*;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use walkdir::WalkDir;

use crate::clients::{ClientId, PathRoot};
use crate::sessions::{normalize_workspace_key, workspace_label_from_key};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Emit a one-time `tracing::warn!` if `path` does not start with the scan's
/// supplied home directory. The scan is NOT blocked — this is a heads-up only.
fn warn_if_escapes_home(home: &Path, client_id: ClientId, path: &Path) {
    if !path.starts_with(home) {
        tracing::warn!(
            client = client_id.as_str(),
            path = %path.display(),
            home = %home.display(),
            "extra scan path is outside $HOME — verify this is intentional"
        );
    }
}

/// User-controlled scanner settings loaded from a config file.
///
/// This is the persistent, declarative counterpart to environment variables
/// like `TOKSCALE_EXTRA_DIRS` — it lives on the `scanner` key inside
/// `~/.config/tokscale/settings.json` and is threaded down into
/// [`scan_all_clients_with_scanner_settings`].
///
/// `#[serde(default)]` at both the struct and field level guarantees that
/// older settings.json files (which have no `scanner` key at all, or an
/// empty `{}`) deserialize cleanly without errors.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ScannerSettings {
    /// Absolute paths to additional OpenCode SQLite databases to scan.
    ///
    /// Use this when the opencode binary was launched with `OPENCODE_DB`
    /// pointing at a location outside the default `~/.local/share/opencode`
    /// data directory, so tokscale's auto-discovery can't find it.
    ///
    /// Paths are merged into the auto-discovered
    /// [`ScanResult::opencode_dbs`] list; duplicates (by canonical path)
    /// are removed and non-existent entries are silently skipped so stale
    /// config does not break the scan. WAL/SHM sidecar files are rejected
    /// with the same `is_opencode_db_filename` check used for
    /// auto-discovery.
    #[serde(default)]
    pub opencode_db_paths: Vec<PathBuf>,
    /// Additional per-client scan roots loaded from settings.json.
    ///
    /// Keys use public client ids like `codex`, `gemini`, and `openclaw`
    /// so the JSON stays stable and human-editable.
    #[serde(default)]
    pub extra_scan_paths: BTreeMap<String, Vec<PathBuf>>,
    /// IANA name of the timezone this device buckets usage days into, e.g.
    /// `"Asia/Seoul"`.
    ///
    /// Which local calendar day a message lands in used to be read from
    /// `chrono::Local` on every scan, so rescanning the same history from a
    /// different zone re-split it across days. The server's monotonic per-day
    /// guard then kept the stale value on one day and accepted the new one on
    /// its neighbour, inflating the total permanently. Recording the zone once
    /// makes the bucket key stable.
    ///
    /// `None` means the device has never pinned, and day keys keep following
    /// `chrono::Local` exactly as before — pinning changes nothing until it
    /// happens. The CLI fills this in on first run (see
    /// `tui::settings::pin_bucket_timezone_if_unset`); `tokscale config set
    /// timezone <zone>` can initialize an unset value or recover an invalid
    /// one. A valid pin cannot be changed because submitted day rows are
    /// monotonic.
    ///
    /// An unparseable value degrades to unpinned rather than failing the scan.
    #[serde(default)]
    pub bucket_timezone: Option<String>,
    /// Machine labels for session folders mirrored from other machines, as
    /// `{ "<folder>": "<label>" }`.
    ///
    /// Every session file under a listed folder is attributed to that label,
    /// so the `machine,model` grouping can split usage by machine. The longest
    /// matching folder wins; see [`crate::machine_label`] for the matching
    /// rules. A malformed value reads as empty instead of failing the load.
    #[serde(
        default,
        deserialize_with = "crate::machine_label::deserialize_machine_labels_lossy",
        skip_serializing_if = "BTreeMap::is_empty"
    )]
    pub machine_labels: BTreeMap<String, String>,
    /// Label for session files under no `machineLabels` folder. Unset means
    /// [`crate::machine_label::DEFAULT_LOCAL_MACHINE_LABEL`].
    #[serde(
        default,
        deserialize_with = "crate::machine_label::deserialize_local_machine_label_lossy",
        skip_serializing_if = "Option::is_none"
    )]
    pub local_machine_label: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CrushDbSource {
    pub db_path: PathBuf,
    pub workspace_key: Option<String>,
    pub workspace_label: Option<String>,
}

/// Result of scanning all session directories
#[derive(Debug)]
pub struct ScanResult {
    pub files: [Vec<PathBuf>; ClientId::COUNT],
    /// All OpenCode SQLite databases discovered under the data dir.
    ///
    /// Includes the default `opencode.db` (used by `latest`/`beta` channels
    /// and anyone with `OPENCODE_DISABLE_CHANNEL_DB=1`) as well as any
    /// channel-suffixed variants such as `opencode-stable.db`,
    /// `opencode-nightly.db`, etc. See upstream logic in opencode's
    /// `packages/opencode/src/storage/db.ts` (`getChannelPath`).
    pub opencode_dbs: Vec<PathBuf>,
    pub copilot_desktop_db: Option<PathBuf>,
    /// Copilot CLI usage database at `~/.copilot/session-store.db`.
    pub copilot_session_store_db: Option<PathBuf>,
    /// Native Copilot CLI session-state event files at `~/.copilot/session-state/*/events.jsonl`.
    pub copilot_session_state_files: Vec<PathBuf>,
    pub synthetic_db: Option<PathBuf>,
    pub kilo_db: Option<PathBuf>,
    pub hermes_db: Option<PathBuf>,
    pub goose_db: Option<PathBuf>,
    pub zed_db: Option<PathBuf>,
    pub kiro_db: Option<PathBuf>,
    pub crush_dbs: Vec<CrushDbSource>,
    /// ZCode v2 CLI usage database at `~/.zcode/cli/db/db.sqlite`.
    pub zcode_db: Option<PathBuf>,
    /// Cherry Studio's own per-invocation usage ledger at
    /// `<appdata>/CherryStudio/Data/cherrystudio.sqlite`. Agent / Claude Code
    /// mode writes Claude Code transcripts (scanned as ordinary files above);
    /// Cherry Studio's built-in chat surfaces only ever wrote this database.
    /// See `sessions::cherrystudio::parse_cherrystudio_sqlite`.
    pub cherrystudio_db: Option<PathBuf>,
    /// Per-agent OpenClaw transcript databases,
    /// `<agents root>/<agentId>/agent/openclaw-agent.sqlite`, discovered under
    /// every OpenClaw agents root the scan covers (default, legacy rebrand
    /// paths, and configured extra roots). Current OpenClaw writes live
    /// transcripts here; the JSONL files in `files` are legacy transcripts and
    /// published archives.
    pub openclaw_dbs: Vec<PathBuf>,
    /// MiMo Code SQLite databases discovered under the data dir.
    pub micode_dbs: Vec<PathBuf>,
    /// Path to the OpenCode legacy JSON directory (for migration cache stat checks)
    pub opencode_json_dir: Option<PathBuf>,
    /// Devin CLI SQLite databases, including the default data path and any
    /// user-configured scan roots.
    pub devin_dbs: Vec<PathBuf>,
    /// Devin CLI per-session JSONL logs (`sessions/<id>/log.jsonl`) discovered
    /// under default and configured CLI roots.
    pub devin_session_logs: Vec<PathBuf>,
    /// Devin CLI per-session metadata files (`sessions/<id>/meta.json`) used
    /// both alongside `log.jsonl` and for Devin Desktop title/session lookup.
    pub devin_session_metas: Vec<PathBuf>,
    /// Devin CLI session directories or entries that exist but could not be
    /// listed or inspected, so their logs may be missing from this scan.
    pub devin_session_unreadable: usize,
    /// VS Code Copilot chat session JSONL files discovered under
    /// `workspaceStorage/*/chatSessions/*.jsonl`, plus the empty-window
    /// store at `globalStorage/emptyWindowChatSessions/*.jsonl`.
    pub copilot_vscode_sessions: Vec<PathBuf>,
    /// BB (`get-bb/bb`) SQLite databases (`bb.db`) discovered under `~/.bb`,
    /// `~/.bb-dev/*/`, or configured extra scan roots.
    pub bb_dbs: Vec<PathBuf>,
    /// Qoder Desktop session migration ledgers (`sessionMigration.sqlite`)
    /// discovered under Electron userData directories (`com.qoder.*` / `com.qodercn.*`).
    pub qoder_migration_dbs: Vec<PathBuf>,
    /// Antigravity CLI per-conversation JSONL transcripts
    /// (`brain/<conv>/.system_generated/logs/transcript.jsonl`), used as a
    /// fallback when a conversation has no `gen_metadata` database rows.
    pub antigravity_cli_transcripts: Vec<PathBuf>,
    /// Antigravity IDE extension per-conversation JSONL transcripts
    /// (`brain/<conv>/.system_generated/logs/transcript.jsonl`), used as a
    /// fallback when a conversation has no `gen_metadata` database rows.
    pub antigravity_extension_transcripts: Vec<PathBuf>,
}

impl Default for ScanResult {
    fn default() -> Self {
        Self {
            files: std::array::from_fn(|_| Vec::new()),
            opencode_dbs: Vec::new(),
            copilot_desktop_db: None,
            copilot_session_store_db: None,
            copilot_session_state_files: Vec::new(),
            synthetic_db: None,
            kilo_db: None,
            hermes_db: None,
            goose_db: None,
            zed_db: None,
            kiro_db: None,
            crush_dbs: Vec::new(),
            zcode_db: None,
            cherrystudio_db: None,
            openclaw_dbs: Vec::new(),
            micode_dbs: Vec::new(),
            opencode_json_dir: None,
            devin_dbs: Vec::new(),
            devin_session_logs: Vec::new(),
            devin_session_metas: Vec::new(),
            devin_session_unreadable: 0,
            copilot_vscode_sessions: Vec::new(),
            bb_dbs: Vec::new(),
            qoder_migration_dbs: Vec::new(),
            antigravity_cli_transcripts: Vec::new(),
            antigravity_extension_transcripts: Vec::new(),
        }
    }
}

impl ScanResult {
    pub fn get(&self, client: ClientId) -> &Vec<PathBuf> {
        &self.files[client as usize]
    }

    pub fn get_mut(&mut self, client: ClientId) -> &mut Vec<PathBuf> {
        &mut self.files[client as usize]
    }

    /// Get total number of files found
    pub fn total_files(&self) -> usize {
        self.files.iter().map(|v| v.len()).sum()
    }

    /// Get all files as a single vector
    pub fn all_files(&self) -> Vec<(ClientId, PathBuf)> {
        let mut result = Vec::with_capacity(self.total_files());

        for client in ClientId::iter() {
            for path in self.get(client) {
                result.push((client, path.clone()));
            }
        }

        result
    }

    /// Every path this scan found, for noticing that a source changed without
    /// parsing it. All fields are named so a new one has to be considered here.
    pub fn source_paths(self) -> Vec<PathBuf> {
        let Self {
            files,
            opencode_dbs,
            copilot_desktop_db,
            copilot_session_store_db,
            copilot_session_state_files,
            synthetic_db,
            kilo_db,
            hermes_db,
            goose_db,
            zed_db,
            kiro_db,
            crush_dbs,
            zcode_db,
            cherrystudio_db,
            openclaw_dbs,
            micode_dbs,
            opencode_json_dir,
            devin_dbs,
            devin_session_logs,
            devin_session_metas,
            devin_session_unreadable: _,
            copilot_vscode_sessions,
            bb_dbs,
            qoder_migration_dbs,
            antigravity_cli_transcripts,
            antigravity_extension_transcripts,
        } = self;
        let mut paths: Vec<PathBuf> = files.into_iter().flatten().collect();
        for group in [
            opencode_dbs,
            copilot_session_state_files,
            openclaw_dbs,
            micode_dbs,
            devin_dbs,
            devin_session_logs,
            devin_session_metas,
            copilot_vscode_sessions,
            bb_dbs,
            qoder_migration_dbs,
            antigravity_cli_transcripts,
            antigravity_extension_transcripts,
        ] {
            paths.extend(group);
        }
        paths.extend(crush_dbs.into_iter().map(|source| source.db_path));
        paths.extend(
            [
                copilot_desktop_db,
                copilot_session_store_db,
                synthetic_db,
                kilo_db,
                hermes_db,
                goose_db,
                zed_db,
                kiro_db,
                zcode_db,
                cherrystudio_db,
                opencode_json_dir,
            ]
            .into_iter()
            .flatten(),
        );
        paths.sort();
        paths.dedup();
        paths
    }

    /// Return every Hermes SQLite database that should be parsed.
    ///
    /// Hermes has a default `state.db` path plus optional profile databases
    /// discovered through `scanner.extraScanPaths.hermes`. The generic
    /// `files` bucket carries the extra profile DBs, so this helper gives
    /// callers a single deduped view without changing older `hermes_db`
    /// consumers that only expect the default path.
    pub fn hermes_db_paths(&self) -> Vec<PathBuf> {
        let mut paths = Vec::new();
        let mut seen: HashSet<PathBuf> = HashSet::new();

        let mut push = |path: &Path| {
            let key = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
            if seen.insert(key) {
                paths.push(path.to_path_buf());
            }
        };

        if let Some(path) = &self.hermes_db {
            push(path);
        }

        for path in self.get(ClientId::Hermes) {
            push(path);
        }

        paths
    }

    /// Return every Zed threads SQLite database that should be parsed.
    pub fn zed_db_paths(&self) -> Vec<PathBuf> {
        let mut paths = Vec::new();
        let mut seen: HashSet<PathBuf> = HashSet::new();

        let mut push = |path: &Path| {
            let key = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
            if seen.insert(key) {
                paths.push(path.to_path_buf());
            }
        };

        if let Some(path) = &self.zed_db {
            push(path);
        }

        for path in self.get(ClientId::Zed) {
            push(path);
        }

        paths
    }

    /// Return every Devin CLI metadata source (`sessions.db` databases and
    /// per-session `meta.json` files) that can resolve Devin Desktop ACP
    /// titles and session ids.
    pub fn devin_lookup_paths(&self) -> Vec<PathBuf> {
        let mut paths = Vec::with_capacity(self.devin_dbs.len() + self.devin_session_metas.len());
        paths.extend(self.devin_dbs.iter().cloned());
        paths.extend(self.devin_session_metas.iter().cloned());
        paths
    }
}

fn expand_tilde_path_with_home(value: &str, home_dir: &str) -> PathBuf {
    if value == "~" {
        return PathBuf::from(home_dir);
    }
    if let Some(relative) = value.strip_prefix("~/") {
        return PathBuf::from(home_dir).join(relative);
    }
    PathBuf::from(value)
}

#[derive(Debug, PartialEq, Eq)]
enum PrimeSessionDirSetting {
    Default,
    Path(PathBuf),
    CurrentDirectory(PathBuf),
}

fn prime_agent_session_dir_from_settings_files(
    global_settings: &Path,
    project_settings: Option<&Path>,
    home_dir: &str,
    current_dir: Option<&Path>,
) -> Option<PrimeSessionDirSetting> {
    fn read_session_dir(path: &Path) -> Option<Option<String>> {
        let content = std::fs::read_to_string(path).ok()?;
        let settings: Value = serde_json::from_str(&content).ok()?;
        match settings.as_object()?.get("sessionDir")? {
            Value::Null => Some(None),
            Value::String(path) => Some(Some(path.clone())),
            _ => None,
        }
    }

    let global = read_session_dir(global_settings);
    let project = project_settings.and_then(read_session_dir);
    project.or(global).map(|setting| match setting {
        None => PrimeSessionDirSetting::Default,
        Some(path) if path.is_empty() => PrimeSessionDirSetting::CurrentDirectory(
            current_dir.unwrap_or_else(|| Path::new("")).to_path_buf(),
        ),
        Some(path) => PrimeSessionDirSetting::Path(expand_tilde_path_with_home(&path, home_dir)),
    })
}

fn prime_agent_session_dir_from_settings(
    agent_dir: &Path,
    home_dir: &str,
) -> Option<PrimeSessionDirSetting> {
    let current_dir = std::env::current_dir().ok();
    let project_settings = current_dir
        .as_ref()
        .map(|cwd| cwd.join(".prime/agent/settings.json"));
    prime_agent_session_dir_from_settings_files(
        &agent_dir.join("settings.json"),
        project_settings.as_deref(),
        home_dir,
        current_dir.as_deref(),
    )
}

/// Resolve Prime Agent's root-session and RLM-artifact scan roots using the
/// same environment precedence and tilde expansion as Prime Agent itself.
pub fn prime_agent_session_roots_with_env_strategy(
    home_dir: &str,
    use_env_roots: bool,
) -> [PathBuf; 2] {
    fn sessions_with_sibling_artifacts(sessions: PathBuf) -> [PathBuf; 2] {
        let artifacts = sessions
            .parent()
            .unwrap_or_else(|| Path::new(""))
            .join("session-artifacts");
        [sessions, artifacts]
    }

    if !use_env_roots {
        let agent_dir = PathBuf::from(home_dir).join(".prime/agent");
        return [
            agent_dir.join("sessions"),
            agent_dir.join("session-artifacts"),
        ];
    }

    let session_override = std::env::var("PRIME_AGENT_SESSION_DIR")
        .ok()
        .or_else(|| std::env::var("PRIME_AGENT_CODING_AGENT_SESSION_DIR").ok());
    if let Some(path) = session_override.filter(|value| !value.is_empty()) {
        return sessions_with_sibling_artifacts(expand_tilde_path_with_home(&path, home_dir));
    }

    let agent_dir = std::env::var("PRIME_AGENT_CODING_AGENT_DIR")
        .ok()
        .filter(|value| !value.is_empty())
        .map(|path| expand_tilde_path_with_home(&path, home_dir))
        .unwrap_or_else(|| PathBuf::from(home_dir).join(".prime/agent"));
    match prime_agent_session_dir_from_settings(&agent_dir, home_dir) {
        Some(PrimeSessionDirSetting::Path(sessions)) => sessions_with_sibling_artifacts(sessions),
        Some(PrimeSessionDirSetting::CurrentDirectory(current_dir)) => {
            [current_dir.clone(), current_dir.join("session-artifacts")]
        }
        Some(PrimeSessionDirSetting::Default) | None => [
            agent_dir.join("sessions"),
            agent_dir.join("session-artifacts"),
        ],
    }
}

pub fn headless_roots_with_env_strategy(home_dir: &str, use_env_roots: bool) -> Vec<PathBuf> {
    if use_env_roots {
        // An empty override would be a root every path starts with, and joining
        // it would resolve client directories against the working directory, so
        // treat it as unset like the other directory overrides.
        if let Some(path) =
            std::env::var_os("TOKSCALE_HEADLESS_DIR").filter(|path| !path.is_empty())
        {
            return vec![PathBuf::from(path)];
        }
    }

    let mut roots = Vec::new();
    roots.push(PathBuf::from(join_native(
        home_dir,
        ".config/tokscale/headless",
    )));

    let mac_root = PathBuf::from(join_native(
        home_dir,
        "Library/Application Support/tokscale/headless",
    ));
    roots.push(mac_root);

    roots
}

pub fn headless_roots(home_dir: &str) -> Vec<PathBuf> {
    headless_roots_with_env_strategy(home_dir, true)
}

pub fn copilot_exporter_path_with_env_strategy(use_env_roots: bool) -> Option<PathBuf> {
    if !use_env_roots {
        return None;
    }

    let path = std::env::var("COPILOT_OTEL_FILE_EXPORTER_PATH").ok()?;
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return None;
    }

    Some(PathBuf::from(trimmed))
}

pub fn copilot_exporter_path() -> Option<PathBuf> {
    copilot_exporter_path_with_env_strategy(true)
}

/// Whether an OpenClaw transcript name is a compaction checkpoint snapshot.
///
/// OpenClaw writes these as `<session>.checkpoint.<uuid>.jsonl`; its archive
/// cleanup can then append a reset/deleted suffix and optionally compress the
/// result. Keep the UUID checks aligned with OpenClaw's classifier so ordinary
/// sessions that merely contain `checkpoint` in their names remain visible.
fn is_openclaw_compaction_checkpoint(file_name: &str) -> bool {
    fn is_uuid(value: &str) -> bool {
        if value.len() != 36 {
            return false;
        }

        value.bytes().enumerate().all(|(index, byte)| match index {
            8 | 13 | 18 | 23 => byte == b'-',
            14 => matches!(byte, b'1'..=b'5'),
            19 => matches!(byte.to_ascii_lowercase(), b'8' | b'9' | b'a' | b'b'),
            _ => byte.is_ascii_hexdigit(),
        })
    }

    let normalized = file_name.strip_suffix(".zst").unwrap_or(file_name);
    let stem = normalized.strip_suffix(".jsonl").or_else(|| {
        [".jsonl.deleted.", ".jsonl.reset."]
            .into_iter()
            .filter_map(|marker| normalized.rfind(marker))
            .max()
            .map(|index| &normalized[..index])
    });
    let Some(stem) = stem else {
        return false;
    };

    let lowercase = stem.to_ascii_lowercase();
    let Some((session_id, checkpoint_id)) = lowercase.rsplit_once(".checkpoint.") else {
        return false;
    };
    !session_id.is_empty() && is_uuid(checkpoint_id)
}

/// Discover `<account>/bayside.sqlite` and `<account>/sessions/<session>/messages.jsonl` under `~/.aside/u`.
///
/// Deliberately NOT `scan_directory`, and not expressible as a pattern there,
/// for two reasons that are both load-bearing:
///
/// 1. `scan_directory` admits a symlinked file (`file_type.is_symlink() &&
///    path.is_file()`) and walks with `WalkDir`'s default link-following off
///    only for directories it has already entered. An Aside account tree sits
///    beside `memory/`, `password-manager/`, `accounts.json` and per-site
///    caches, so a transcript-shaped symlink is enough to read a credential
///    file through the scanner. `symlink_metadata` refuses the link itself,
///    which is why the checks below never follow one — see
///    `aside_discovery_does_not_follow_account_or_transcript_symlinks`.
/// 2. The layout has to be pinned at every level, not just by filename. A
///    session's sibling `artifacts/` and `tmp/` directories hold downloads and
///    screenshots, and only the exact
///    `<account>/sessions/<session>/messages.jsonl` depth carries usage.
///
/// `ClientId::Aside`'s declared `pattern` is therefore inert: this function
/// ignores it, and the generic walker is never asked for this client.
fn scan_aside_accounts(root: &Path) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    let Ok(accounts) = std::fs::read_dir(root) else {
        return paths;
    };
    for account in accounts.flatten() {
        if !account.file_type().is_ok_and(|kind| kind.is_dir()) {
            continue;
        }
        let bayside_db = account.path().join("bayside.sqlite");
        if std::fs::symlink_metadata(&bayside_db).is_ok_and(|meta| meta.is_file()) {
            paths.push(bayside_db);
        }
        let sessions = account.path().join("sessions");
        if !std::fs::symlink_metadata(&sessions).is_ok_and(|meta| meta.is_dir()) {
            continue;
        }
        let Ok(entries) = std::fs::read_dir(sessions) else {
            continue;
        };
        for session in entries.flatten() {
            if !session.file_type().is_ok_and(|kind| kind.is_dir()) {
                continue;
            }
            let transcript = session.path().join("messages.jsonl");
            if std::fs::symlink_metadata(&transcript).is_ok_and(|meta| meta.is_file()) {
                paths.push(transcript);
            }
        }
    }
    paths.sort_unstable();
    paths
}

struct DiscoveredFile {
    path: PathBuf,
    /// Regular non-symlink child dirent (`depth > 0`) from `WalkDir`.
    regular_dirent: bool,
}

/// Resolves regular `WalkDir` leaves via cached parent canonicalization; symlinks
/// and `depth == 0` roots fall back to `std::fs::canonicalize`.
#[derive(Default)]
struct CanonicalPathCache {
    dirs: HashMap<PathBuf, Option<PathBuf>>,
    direct_paths: HashSet<PathBuf>,
}

impl CanonicalPathCache {
    fn mark_direct(&mut self, path: &Path) {
        self.direct_paths.insert(path.to_path_buf());
    }

    fn canonicalize_discovered(&mut self, entry: &DiscoveredFile) -> PathBuf {
        if !entry.regular_dirent {
            self.mark_direct(&entry.path);
            return std::fs::canonicalize(&entry.path).unwrap_or_else(|_| entry.path.clone());
        }
        self.canonicalize_regular(&entry.path)
    }

    fn canonicalize_known(&mut self, path: &Path) -> PathBuf {
        if self.direct_paths.contains(path) {
            return std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        }
        self.canonicalize_regular(path)
    }

    fn canonicalize_regular(&mut self, path: &Path) -> PathBuf {
        if let (Some(parent), Some(file_name)) = (path.parent(), path.file_name()) {
            if let Some(cached) = self.dirs.get(parent) {
                if let Some(canonical_parent) = cached {
                    return canonical_parent.join(file_name);
                }
            } else {
                let resolved = std::fs::canonicalize(parent).ok();
                let result = resolved.as_ref().map(|dir| dir.join(file_name));
                self.dirs.insert(parent.to_path_buf(), resolved);
                if let Some(key) = result {
                    return key;
                }
            }
        }
        std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
    }
}

/// Scan a single directory for session files
pub fn scan_directory(root: &str, pattern: &str) -> Vec<PathBuf> {
    scan_directory_entries(root, pattern)
        .into_iter()
        .map(|entry| entry.path)
        .collect()
}

fn scan_directory_entries(root: &str, pattern: &str) -> Vec<DiscoveredFile> {
    if !std::path::Path::new(root).exists() {
        return Vec::new();
    }

    if pattern == "mcode-runtime" {
        return crate::sessions::mcode::runtime::manifests(Path::new(root))
            .into_iter()
            .map(|path| DiscoveredFile {
                path,
                regular_dirent: true,
            })
            .collect();
    }

    // #1153: `~/.config/Code/logs` can hold tens of thousands of entries
    // (34,598 measured) from many extensions. The `codebuddy-extension-log`
    // pattern only cares about `Tencent-Cloud.coding-copilot`, and every
    // extension -- CodeBuddy included -- gets its own directory under an
    // `exthost` parent. Pruning the siblings there drops the bulk of the tree.
    //
    // Deliberately keyed on the parent and not on the entry's own name: the
    // CodeBuddy directory sits at `logs/<timestamp>/window<N>/exthost/...`, so
    // admitting only directories named after the extension would prune the
    // timestamp level and find nothing at all. Anything whose parent is not
    // `exthost` is descended into, which keeps an unfamiliar layout correct
    // and merely unpruned.
    let prune_extension_siblings = pattern == "codebuddy-extension-log";

    let mut entries: Vec<DiscoveredFile> = WalkDir::new(root)
        .into_iter()
        .filter_entry(|e| {
            if !prune_extension_siblings || !e.file_type().is_dir() {
                return true;
            }
            let under_exthost = e
                .path()
                .parent()
                .and_then(Path::file_name)
                .is_some_and(|parent| parent.eq_ignore_ascii_case("exthost"));
            !under_exthost
                || e.file_name()
                    .eq_ignore_ascii_case("Tencent-Cloud.coding-copilot")
        })
        .filter_map(|e| e.ok())
        .filter(|e| {
            let path = e.path();
            // WalkDir already knows the entry type from the directory read, so
            // trust it for the common regular-file case and avoid a redundant
            // stat() per file (warm scans over huge trees were stat-bound).
            // Symlinks still fall back to a following stat to preserve behavior.
            let file_type = e.file_type();
            let is_file = file_type.is_file() || (file_type.is_symlink() && path.is_file());
            if !is_file {
                return false;
            }

            let file_name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");

            let is_in_archive_dir = path.components().any(|c| {
                c.as_os_str()
                    .to_string_lossy()
                    .eq_ignore_ascii_case("archive")
            });

            match pattern {
                "*.json" => file_name.ends_with(".json"),
                "*.json|*.jsonl" => file_name.ends_with(".json") || file_name.ends_with(".jsonl"),
                "*.jsonl" => file_name.ends_with(".jsonl"),
                "usage-*.jsonl" => {
                    path.parent() == Some(Path::new(root))
                        && file_name
                            .strip_prefix("usage-")
                            .and_then(|name| name.strip_suffix(".jsonl"))
                            .is_some_and(|date| {
                                date.len() == 10
                                    && chrono::NaiveDate::parse_from_str(date, "%Y-%m-%d").is_ok()
                            })
                }
                "*.jsonl|*.jsonl.zst" => {
                    file_name.ends_with(".jsonl")
                        // Prefer the live copy, even for rows without a dedup key.
                        || (file_name.ends_with(".jsonl.zst")
                            && !path.with_extension("").is_file())
                }
                "proma-session" => {
                    file_name.ends_with(".jsonl")
                        && file_type.is_file()
                        && (Path::new(root)
                            .file_name()
                            .is_none_or(|n| n != "agent-sessions")
                            || path.parent() == Some(Path::new(root)))
                }
                "prime-agent-session" => {
                    file_name.ends_with(".jsonl") && file_name != "rlm-subagents.jsonl"
                }
                "*.ndjson" => file_name.ends_with(".ndjson"),
                "*.ndjson|*.db" => file_name.ends_with(".ndjson") || file_name.ends_with(".db"),
                "*.log" => file_name.ends_with(".log"),
                "codebuddy-extension-log" => {
                    file_name.ends_with(".log")
                        && path.components().any(|component| {
                            component
                                .as_os_str()
                                .to_string_lossy()
                                .eq_ignore_ascii_case("Tencent-Cloud.coding-copilot")
                        })
                }
                // OpenClaw and Codex: live transcripts plus every copy made
                // by appending a suffix to the `.jsonl` name — published
                // archives (`<id>.jsonl.deleted.<ts>`, `<id>.jsonl.reset.<ts>`, and
                // their zstd form `<id>.jsonl.zst`),
                // doctor backups (`<id>.jsonl.pre-doctor-<repair>-<ts>.bak`) and
                // quarantined files (`<id>.jsonl.broken-<reason>-<ts>`). They
                // are all the transcript format and the parser dedups the
                // copies, so a backup that outlived its original still counts
                // and one that did not counts once. The Codex plugin's binding
                // sidecars (`<id>.jsonl.codex-app-server.json[.migrated]`) are
                // JSON metadata, not transcripts: a suffix that ends in `.json`
                // or `.json.migrated` is excluded, and nothing else is.
                // Compaction checkpoint snapshots (`<session>.checkpoint.<uuid>.jsonl`
                // and their archived or compressed forms) are OpenClaw's own
                // bookkeeping, not usage; they are excluded before the suffix
                // rule so an archived checkpoint cannot slip in as a copy.
                "*.jsonl*" => {
                    !is_openclaw_compaction_checkpoint(file_name)
                        && match file_name.split_once(".jsonl") {
                            Some((stem, suffix)) if !stem.is_empty() => {
                                suffix.is_empty()
                                    || (suffix.starts_with('.')
                                        && !suffix.ends_with(".json")
                                        && !suffix.ends_with(".json.migrated"))
                            }
                            _ => false,
                        }
                }
                "*.csv" => file_name.ends_with(".csv"),
                "usage*.csv" => {
                    if is_in_archive_dir {
                        return false;
                    }

                    if file_name == "usage.csv" {
                        return true;
                    }

                    // Accept only per-account files: usage.<account>.csv
                    if !file_name.starts_with("usage.") || !file_name.ends_with(".csv") {
                        return false;
                    }

                    // Exclude legacy backups like usage.backup-<ts>.csv
                    if file_name.starts_with("usage.backup") {
                        return false;
                    }

                    true
                }
                "usage*.json" => {
                    if is_in_archive_dir {
                        return false;
                    }

                    if file_name == "usage.json" {
                        return true;
                    }

                    if !file_name.starts_with("usage.") || !file_name.ends_with(".json") {
                        return false;
                    }

                    if file_name.starts_with("usage.backup") {
                        return false;
                    }

                    true
                }
                // Cursor cache: JSON is the current format, CSV is legacy. Both
                // are matched so a cache written before the JSON switch still
                // parses; sibling de-duplication (JSON wins) happens after the
                // scan so a co-existing CSV never double-counts.
                "usage*.json|usage*.csv" => {
                    if is_in_archive_dir {
                        return false;
                    }

                    if file_name == "usage.json" || file_name == "usage.csv" {
                        return true;
                    }

                    if !file_name.starts_with("usage.")
                        || !(file_name.ends_with(".json") || file_name.ends_with(".csv"))
                    {
                        return false;
                    }

                    if file_name.starts_with("usage.backup") {
                        return false;
                    }

                    true
                }
                // Unlike Raven's daily files, Empryo names ledgers by month.
                "empryo-usage" => file_name.starts_with("usage-") && file_name.ends_with(".jsonl"),
                "session-*.json" => {
                    file_name.starts_with("session-") && file_name.ends_with(".json")
                }
                "session_*.json" => {
                    file_name.starts_with("session_") && file_name.ends_with(".json")
                }
                "T-*.json" => file_name.starts_with("T-") && file_name.ends_with(".json"),
                "*.settings.json" => file_name.ends_with(".settings.json"),
                "kiro-globalstorage" => {
                    file_name.ends_with(".chat")
                        || file_name.ends_with(".json")
                        || path.extension().is_none()
                }
                // Kiro IDE (VS Code-based) session layout on disk:
                //   ~/.kiro/sessions/<workspace>/sess_<uuid>/session.json
                //   ~/.kiro/sessions/<workspace>/sess_<uuid>/messages.jsonl
                // Anchor discovery on `session.json` (the metadata file); the
                // parser reads the sibling `messages.jsonl` itself. Requiring a
                // `sess_*` parent keeps this from colliding with the CLI layout
                // (`~/.kiro/sessions/cli/*.json`) that shares the same tree.
                "kiro-ide-session" => {
                    file_name == "session.json"
                        && path
                            .parent()
                            .and_then(|parent| parent.file_name())
                            .and_then(|name| name.to_str())
                            .map(|name| name.starts_with("sess_"))
                            .unwrap_or(false)
                }
                "sessions.json" => file_name == "sessions.json",
                // Mistral Vibe (CLI): session directories contain `meta.json`
                // with session metadata. The unified session store (current
                // Vibe) nests it as `unified/<uuid>/meta.json` and keeps no
                // cumulative token counts there — the parser aggregates the
                // sibling `journal/*.jsonl` instead. The older `session_*`
                // directories carried a `stats` block directly in `meta.json`.
                // Legacy Vibe 1.x stored one flat `<prefix>_*.json` per
                // session, where the prefix is configurable
                // (`session_logging.session_prefix`, default `session`) and is
                // the agent name for a subagent, so the suffix rather than the
                // prefix is what identifies these.
                //
                // Two sibling files share the directory and must not be parsed
                // as sessions: the shared index `.session_index.json` and the
                // atomic-write temporaries, which `NamedTemporaryFile` names
                // `tmp<random>.json.tmp` / `.session_index.<random>.tmp`. Both
                // are excluded by leading dot and by suffix rather than by a
                // `session_` prefix they never carry.
                "vibe-session" => {
                    if file_name == "meta.json" {
                        true
                    } else {
                        // Upstream's own migration globs the save directory
                        // non-recursively (`Path(save_dir).glob("<prefix>_*.json")`),
                        // so a legacy session is a direct child of the root and
                        // never nested. Requiring that keeps per-session
                        // `attachments/` snapshots out of the scan.
                        file_name.ends_with(".json")
                            && !file_name.starts_with('.')
                            && !file_name.ends_with(".json.tmp")
                            && path.parent() == Some(Path::new(root))
                    }
                }
                // DeepSeek Harness: one JSONL transcript per session at any
                // depth under `~/.dsh/sessions/`. The `.zstd` suffix marks the
                // physical encoding only — a backend configured with
                // `compression: none` writes the same rows to a plain
                // `session.jsonl` in the same directory — so both spellings
                // are session logs and the parser sniffs the frame magic.
                // Current DSH versions the on-disk format in the file name
                // (`session.v<N>.jsonl[.zstd]`), so accept those too.
                "dsh-session-log" => {
                    let base = file_name.strip_suffix(".zstd").unwrap_or(file_name);
                    base == "session.jsonl"
                        || base
                            .strip_prefix("session.v")
                            .and_then(|rest| rest.strip_suffix(".jsonl"))
                            .map(|version| {
                                !version.is_empty() && version.bytes().all(|b| b.is_ascii_digit())
                            })
                            .unwrap_or(false)
                }
                "wire.jsonl" => file_name == "wire.jsonl",
                "fx-usage" => {
                    file_name == "usage-v2.json"
                        || (file_name == "log.jsonl"
                            && path.parent().and_then(Path::parent).is_some_and(|dir| {
                                dir == Path::new(root).join("v2")
                                    || (Path::new(root)
                                        .file_name()
                                        .is_some_and(|name| name == "v2")
                                        && dir == Path::new(root))
                            }))
                }
                "updates.jsonl" => file_name == "updates.jsonl",
                "usage.json" => {
                    file_name == "usage.json"
                        && !path
                            .parent()
                            .is_some_and(|dir| dir.join("updates.jsonl").is_file())
                }
                "grok-home-root" => {
                    let under_legacy_sessions =
                        path.strip_prefix(Path::new(root)).ok().is_some_and(|rel| {
                            let mut prev_is_agent_host = false;
                            for comp in rel.components() {
                                if let std::path::Component::Normal(name) = comp {
                                    let Some(s) = name.to_str() else {
                                        prev_is_agent_host = false;
                                        continue;
                                    };
                                    if s.eq_ignore_ascii_case("sessions") && !prev_is_agent_host {
                                        return true;
                                    }
                                    prev_is_agent_host = s.eq_ignore_ascii_case("agent-host");
                                } else {
                                    prev_is_agent_host = false;
                                }
                            }
                            false
                        });
                    file_name == "updates.jsonl"
                        || (file_name == "usage.json"
                            && !under_legacy_sessions
                            && !path
                                .parent()
                                .is_some_and(|dir| dir.join("updates.jsonl").is_file()))
                }
                "updates.jsonl|usage.json" => {
                    file_name == "updates.jsonl"
                        || (file_name == "usage.json"
                            && !path
                                .parent()
                                .is_some_and(|dir| dir.join("updates.jsonl").is_file()))
                }
                "unified.jsonl" => file_name == "unified.jsonl",
                // Sable: one append-only usage log as a direct child of its
                // config directory (`~/.sable` or `$SABLE_HOME`). Requiring
                // the direct parent keeps copies nested under session or
                // backup directories out of the scan; the parser dedupes by
                // event id across any copies that do get scanned.
                "usage.jsonl" => {
                    file_name == "usage.jsonl" && path.parent() == Some(Path::new(root))
                }
                "events.jsonl" => file_name == "events.jsonl",
                // Muse Code: one `session.jsonl` per session directory at any
                // depth under `muse/sessions/`, including `subagent/<uuid>/`.
                "session.jsonl" => file_name == "session.jsonl",
                "ui_messages.json" => file_name == "ui_messages.json",
                "cline-cli-messages" => file_name.ends_with(".messages.json"),
                "session-usage.json" => file_name == "session-usage.json",
                "chat-messages.json" => file_name == "chat-messages.json",
                "workbuddy.db" => file_name == "workbuddy.db",
                "studio.db" => file_name == "studio.db",
                "sessions.db" => file_name == "sessions.db",
                "state.db" => file_name == "state.db",
                "threads.db" => file_name == "threads.db",
                "bb.db" => file_name == "bb.db",
                // Antigravity CLI conversation databases. `ends_with(".db")`
                // naturally rejects the `.db-wal`/`.db-shm`/`.db-journal`
                // sidecars SQLite writes alongside the main file.
                "*.db" => file_name.ends_with(".db"),
                // A user-selected MiMo file may be a renamed shared store.
                // Directory roots still discover only known engine filenames,
                // never every unrelated SQLite database below that directory.
                "micode-db" => {
                    (e.depth() == 0 && path.extension().is_some_and(|ext| ext == "db"))
                        || is_micode_db_filename(file_name)
                }
                _ => false,
            }
        })
        .map(|e| {
            let file_type = e.file_type();
            DiscoveredFile {
                regular_dirent: e.depth() > 0 && file_type.is_file() && !file_type.is_symlink(),
                path: e.into_path(),
            }
        })
        .collect();
    // Sort for deterministic ordering. sort_unstable_by() is sufficient (no stability
    // requirement for PathBuf) and avoids allocation. Note: ordering is byte-lexical,
    // not case-normalized (known Windows/macOS caveat for mixed-case paths).
    entries.sort_unstable_by(|a, b| a.path.cmp(&b.path));
    entries
}

/// Parse a `TOKSCALE_EXTRA_DIRS`-formatted string into (ClientId, path) pairs.
///
/// Format: comma-separated `client:path` pairs.
/// Example: `"claude:/path/to/mac/sessions,openclaw:/other/path"`
///
/// Only returns entries whose client is present in `enabled`.
/// This is a pure function — the caller is responsible for reading the
/// environment variable and passing its value here.
pub fn parse_extra_dirs(value: &str, enabled: &HashSet<ClientId>) -> Vec<(ClientId, String)> {
    if value.is_empty() {
        return Vec::new();
    }

    value
        .split(',')
        .filter_map(|entry| {
            let entry = entry.trim();
            let (client_str, path) = entry.split_once(':')?;
            let client_id = ClientId::from_str(client_str.trim())?;
            if !enabled.contains(&client_id) || !supports_extra_dir_scanning(client_id) {
                return None;
            }
            let path = path.trim().to_string();
            if path.is_empty() {
                return None;
            }
            Some((client_id, path))
        })
        .collect()
}

pub fn extra_scan_paths_for(
    settings: &ScannerSettings,
    enabled: &HashSet<ClientId>,
) -> Vec<(ClientId, PathBuf)> {
    settings
        .extra_scan_paths
        .iter()
        .filter_map(|(client_str, paths)| {
            let client_id = ClientId::from_str(client_str)?;
            if !enabled.contains(&client_id) || !supports_extra_dir_scanning(client_id) {
                return None;
            }
            Some(
                paths
                    .iter()
                    .filter(|path| !path.as_os_str().is_empty())
                    .cloned()
                    .map(move |path| (client_id, path)),
            )
        })
        .flatten()
        .collect()
}

/// Join `root` and a `/`-joined relative literal with native separators
/// throughout — the same spelling `ClientDef::resolve_path_with_env_strategy`
/// produces. `Path::join` only normalizes the junction, so the relative half's
/// own `/` separators would survive untouched on Windows (#1048).
fn join_native(root: &str, relative: &str) -> String {
    join_native_path(std::path::Path::new(root), relative)
        .to_string_lossy()
        .into_owned()
}

fn join_native_path(root: &std::path::Path, relative: &str) -> std::path::PathBuf {
    let mut path = root.to_path_buf();
    for component in std::path::Path::new(relative).components() {
        path.push(component.as_os_str());
    }
    path
}

/// Additional conversation-database roots of Antigravity IDE/desktop extension installs.
///
/// Stable and Insiders builds use sibling application directories beneath the
/// Gemini home. The client definition already scans the stable root under
/// `<home>/.gemini`; add the IDE and Insiders siblings there, plus all three
/// app roots under a distinct `GEMINI_CLI_HOME`. Explicit `--home` scans disable that override,
/// and canonical Gemini homes are deduplicated before roots are expanded.
fn additional_antigravity_extension_conversation_roots(
    home_dir: &str,
    use_env_roots: bool,
) -> Vec<PathBuf> {
    let default_gemini_home = join_native_path(Path::new(home_dir), ".gemini");
    let mut roots: Vec<_> = ["antigravity-ide", "antigravity-insiders"]
        .into_iter()
        .map(|app_dir| default_gemini_home.join(app_dir).join("conversations"))
        .collect();

    if use_env_roots {
        let env_gemini_home = PathBuf::from(
            PathRoot::EnvVar {
                var: "GEMINI_CLI_HOME",
                fallback_relative: ".gemini",
            }
            .resolve_with_env_strategy(home_dir, use_env_roots),
        );
        let default_key = std::fs::canonicalize(&default_gemini_home)
            .unwrap_or_else(|_| default_gemini_home.clone());
        let env_key =
            std::fs::canonicalize(&env_gemini_home).unwrap_or_else(|_| env_gemini_home.clone());
        if env_key != default_key {
            roots.extend(
                ["antigravity", "antigravity-ide", "antigravity-insiders"]
                    .into_iter()
                    .map(|app_dir| env_gemini_home.join(app_dir).join("conversations")),
            );
        }
    }

    roots
}

/// Discover T3 Code Antigravity ACP provider directories (`antigravity-acp`).
fn discover_t3_antigravity_cli_parent_roots(home_dir: &str, use_env_roots: bool) -> Vec<PathBuf> {
    let t3_home = if use_env_roots {
        std::env::var("T3CODE_HOME")
            .ok()
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
            .map(|value| expand_tilde_path_with_home(&value, home_dir))
            .unwrap_or_else(|| PathBuf::from(home_dir).join(".t3"))
    } else {
        PathBuf::from(home_dir).join(".t3")
    };
    let providers_dir = join_native_path(&t3_home, "userdata/providers/antigravity");
    let Ok(providers) = std::fs::read_dir(providers_dir) else {
        return Vec::new();
    };
    let mut roots = providers
        .filter_map(|entry| entry.ok())
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .map(|entry| join_native_path(&entry.path(), "antigravity-acp"))
        .filter(|path| path.is_dir())
        .collect::<Vec<_>>();
    roots.sort_unstable();
    roots
}

/// Discover Antigravity CLI conversations held in T3 Code's isolated
/// per-provider homes.
///
/// The standard client location derives from `GEMINI_CLI_HOME`, but T3 starts
/// differently named providers with their own roots. Restrict discovery to the
/// single provider-home level and its known conversations directory, rather
/// than recursing through the much larger brain/transcript trees underneath.
fn discover_t3_antigravity_cli_conversation_roots(
    home_dir: &str,
    use_env_roots: bool,
) -> Vec<PathBuf> {
    discover_t3_antigravity_cli_parent_roots(home_dir, use_env_roots)
        .into_iter()
        .map(|parent| parent.join("conversations"))
        .filter(|path| path.is_dir())
        .collect()
}

/// Electron's userData location varies by platform. Check the conventional
/// home-relative layouts as well so an offline copy works with --home.
/// An explicit home must never pick up the host's roaming/config directory.
fn orca_app_data_dirs(home_dir: &str, use_env_roots: bool) -> Vec<PathBuf> {
    let mut bases = ["AppData/Roaming", "Library/Application Support", ".config"]
        .map(|dir| join_native_path(Path::new(home_dir), dir))
        .to_vec();
    if use_env_roots && cfg!(any(windows, target_os = "linux")) {
        let variable = if cfg!(windows) {
            "APPDATA"
        } else {
            "XDG_CONFIG_HOME"
        };
        if let Some(root) = std::env::var_os(variable)
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
        {
            bases.push(root);
        }
    }

    dedup_dbs_by_canonical_path(bases.into_iter().map(|base| base.join("orca")))
}

pub(crate) const ORCA_ANTIGRAVITY_SESSION_CONTAINERS: [&str; 2] =
    ["agy-sessions", "antigravity-chat"];

fn orca_antigravity_agent_dirs(home_dir: &str, use_env_roots: bool) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    for orca_dir in orca_app_data_dirs(home_dir, use_env_roots) {
        for container in ORCA_ANTIGRAVITY_SESSION_CONTAINERS {
            let Ok(entries) = std::fs::read_dir(orca_dir.join(container)) else {
                continue;
            };
            for agent in entries.flatten() {
                if agent.file_type().is_ok_and(|kind| kind.is_dir()) {
                    dirs.push(agent.path());
                }
            }
        }
    }
    dirs.sort_unstable();
    dirs
}

fn orca_conversation_roots(home_dir: &str, use_env_roots: bool) -> Vec<PathBuf> {
    let mut roots: Vec<PathBuf> = orca_antigravity_agent_dirs(home_dir, use_env_roots)
        .into_iter()
        .map(|agent| agent.join("conversations"))
        .filter(|conversations| {
            conversations
                .symlink_metadata()
                .is_ok_and(|meta| meta.is_dir())
        })
        .collect();
    roots.sort_unstable();
    roots
}

fn discover_antigravity_cli_parent_roots(home_dir: &str, use_env_roots: bool) -> Vec<PathBuf> {
    let gemini_home = PathBuf::from(
        ClientId::AntigravityCli
            .data()
            .root
            .resolve_with_env_strategy(home_dir, use_env_roots),
    );
    let mut candidates = vec![
        gemini_home.join("antigravity-cli"),
        gemini_home.join("antigravity-acp"),
    ];
    candidates.extend(discover_t3_antigravity_cli_parent_roots(
        home_dir,
        use_env_roots,
    ));
    candidates.extend(orca_antigravity_agent_dirs(home_dir, use_env_roots));
    dedup_dbs_by_canonical_path(candidates.into_iter().filter(|dir| dir.is_dir()))
}

fn discover_antigravity_extension_parent_roots(
    home_dir: &str,
    use_env_roots: bool,
) -> Vec<PathBuf> {
    let default_gemini_home = join_native_path(Path::new(home_dir), ".gemini");
    let mut candidates = vec![default_gemini_home.join("antigravity")];
    candidates.extend(
        additional_antigravity_extension_conversation_roots(home_dir, use_env_roots)
            .into_iter()
            .filter_map(|conv_dir| conv_dir.parent().map(Path::to_path_buf)),
    );
    dedup_dbs_by_canonical_path(candidates.into_iter().filter(|dir| dir.is_dir()))
}

fn antigravity_parent_from_extra_path(path: &Path) -> Option<PathBuf> {
    let parent = match path.file_name().and_then(|name| name.to_str()) {
        Some("conversations" | "brain") => path.parent()?.to_path_buf(),
        _ => path.to_path_buf(),
    };
    parent.is_dir().then_some(parent)
}

fn discover_antigravity_transcripts(parent_roots: &[PathBuf]) -> Vec<PathBuf> {
    let mut transcripts = Vec::new();
    for root in parent_roots {
        let brain_dir = root.join("brain");
        let Ok(convs) = std::fs::read_dir(brain_dir) else {
            continue;
        };
        for conv in convs.filter_map(Result::ok) {
            let conv_path = conv.path();
            if !conv_path.is_dir() {
                continue;
            }
            let transcript = conv_path
                .join(".system_generated")
                .join("logs")
                .join("transcript.jsonl");
            if transcript.is_file() {
                transcripts.push(transcript);
            }
        }
    }
    dedup_dbs_by_canonical_path(transcripts)
}

pub fn built_in_extra_scan_paths_for(
    home_dir: &str,
    enabled: &HashSet<ClientId>,
    use_env_roots: bool,
) -> Vec<(ClientId, PathBuf)> {
    let mut paths = Vec::new();

    if enabled.contains(&ClientId::AntigravityCli) {
        let gemini_home = ClientId::AntigravityCli
            .data()
            .root
            .resolve_with_env_strategy(home_dir, use_env_roots);
        let acp = join_native_path(Path::new(&gemini_home), "antigravity-acp/conversations");
        if acp.is_dir() {
            paths.push((ClientId::AntigravityCli, acp));
        }
        paths.extend(
            discover_t3_antigravity_cli_conversation_roots(home_dir, use_env_roots)
                .into_iter()
                .chain(orca_conversation_roots(home_dir, use_env_roots))
                .map(|path| (ClientId::AntigravityCli, path)),
        );
    }

    if enabled.contains(&ClientId::AntigravityExtension) {
        paths.extend(
            additional_antigravity_extension_conversation_roots(home_dir, use_env_roots)
                .into_iter()
                .map(|path| (ClientId::AntigravityExtension, path)),
        );
    }

    if enabled.contains(&ClientId::Claude) {
        // `transcripts` is a sibling of the registered `projects` root, not a
        // fixed offset from `home_dir` — resolving through the client's own
        // `root` keeps this in sync with CLAUDE_CONFIG_DIR (#1048-adjacent:
        // this dir moves whenever the primary root does), and respecting
        // `use_env_roots` keeps parity with the `Grok` root resolved just
        // above this function's only caller.
        let claude_root = ClientId::Claude
            .data()
            .root
            .resolve_with_env_strategy(home_dir, use_env_roots);
        paths.push((
            ClientId::Claude,
            PathBuf::from(join_native(&claude_root, "transcripts")),
        ));
        paths.extend(
            crate::cc_mirror::discover_claude_project_roots(Path::new(home_dir))
                .into_iter()
                .map(|path| (ClientId::Claude, path)),
        );
        paths.extend(
            crate::claude_desktop::transcript_roots(Path::new(home_dir))
                .into_iter()
                .map(|path| (ClientId::Claude, path)),
        );
    }

    if enabled.contains(&ClientId::Amp) {
        // Amp moved threads server-side; the primary root is now the
        // `tokscale amp sync` cache. Older Amp builds wrote thread files here,
        // so keep reading them and choose one copy of each shared thread.
        let xdg_data = PathRoot::XdgData.resolve_with_env_strategy(home_dir, use_env_roots);
        paths.push((
            ClientId::Amp,
            PathBuf::from(join_native(&xdg_data, "amp/threads")),
        ));
    }

    if enabled.contains(&ClientId::Senpi) {
        // The user layer applies to every project that does not override it,
        // so it is read once rather than per discovered project.
        // Only a usable user-level `state_dir` propagates; a user `task` block
        // without one leaves each project on its own default layout.
        let user_state_dir = senpi_user_state_dir(home_dir);
        // OmO Native has exactly one built-in location. A relocated OmO agent
        // or sessions directory is configured persistently through
        // `scanner.extraScanPaths.senpi` in settings.json, which accepts either
        // the agent dir or its `sessions/` dir and also discovers the task
        // children those transcripts point at (see `extra_scan_paths_for`
        // below). Tokscale deliberately reads no OmO-specific environment
        // variable for this.
        let omo_sessions = join_native_path(Path::new(home_dir), ".omo/agent/sessions");

        if use_env_roots {
            let env_session_dir = std::env::var_os("SENPI_CODING_AGENT_SESSION_DIR")
                .filter(|path| !path.to_string_lossy().trim().is_empty());
            if let Some(path) = &env_session_dir {
                paths.push((ClientId::Senpi, PathBuf::from(path)));
            }

            if let Ok(current_dir) = std::env::current_dir() {
                paths.push((
                    ClientId::Senpi,
                    senpi_omo_children_root(&current_dir, user_state_dir.as_deref()),
                ));
            }

            // OmO task children live inside each project (`.omo/senpi-task/children`),
            // so the cwd- and home-derived roots only cover the project tokscale
            // happens to run from and the home directory. Recover every other
            // project root from the global sessions tree, where each per-project
            // subdirectory's transcripts record the true `cwd` in their header line.
            //
            // OmO Native (omo-ai 5.1.0+) keeps its sessions under `~/.omo/agent/sessions`
            // instead of legacy `~/.senpi/agent/sessions`. Include both sessions trees
            // so child roots of every project are recovered whichever layout is in use.
            let senpi_root = ClientId::Senpi
                .data()
                .root
                .resolve_with_env_strategy(home_dir, use_env_roots);
            let mut sessions_roots = vec![
                PathBuf::from(join_native(&senpi_root, "sessions")),
                omo_sessions.clone(),
            ];
            if let Some(path) = &env_session_dir {
                sessions_roots.push(PathBuf::from(path));
            }
            for sessions_root in sessions_roots {
                paths.extend(
                    discover_senpi_omo_children_roots(&sessions_root, user_state_dir.as_deref())
                        .into_iter()
                        .map(|path| (ClientId::Senpi, path)),
                );
            }
        }

        // OmO's home-agent project store keeps task children under
        // `~/.omo/agent/projects/<project>-<hash>/senpi-task/children`, keyed by
        // a hashed name rather than beneath the project's `cwd`.
        if let Ok(projects) =
            std::fs::read_dir(join_native_path(Path::new(home_dir), ".omo/agent/projects"))
        {
            paths.extend(
                projects
                    .filter_map(|entry| entry.ok())
                    .map(|entry| entry.path().join("senpi-task").join("children"))
                    .filter(|children| children.is_dir())
                    .map(|children| (ClientId::Senpi, children)),
            );
        }
        // Sub-agent runs also land in `~/.omo/memory/agents/<agent>/runtime/transcripts`.
        paths.push((
            ClientId::Senpi,
            join_native_path(Path::new(home_dir), ".omo/memory"),
        ));
        paths.push((ClientId::Senpi, omo_sessions));
        paths.push((
            ClientId::Senpi,
            senpi_omo_children_root(Path::new(home_dir), user_state_dir.as_deref()),
        ));
    }

    if enabled.contains(&ClientId::Qoder) {
        // Qoder CN (`@qodercn-ai/qoderclicn` and Qoder CN Desktop) uses
        // `~/.qoder-cn` by default and honors `QODERCN_CONFIG_DIR`.
        let qoder_cn_root = PathRoot::EnvVar {
            var: "QODERCN_CONFIG_DIR",
            fallback_relative: ".qoder-cn",
        }
        .resolve_with_env_strategy(home_dir, use_env_roots);
        paths.push((
            ClientId::Qoder,
            PathBuf::from(join_native(&qoder_cn_root, "projects")),
        ));
    }

    paths
}

/// How much of a Senpi session file the project-root probe may read. The
/// `{"type":"session",...}` header is the first line and stays well under 1KB
/// in practice; the cap only bounds pathological files.
const SENPI_SESSION_HEADER_MAX_BYTES: u64 = 8 * 1024;

/// What one `.omo` config layer says about OmO's task state directory.
///
/// The three cases are deliberately distinct. OmO's merge replaces the whole
/// `task` block rather than deep-merging it, so a layer that declares `task`
/// silences the layer above it even when it names no usable `state_dir` — that
/// is [`OmoTaskState::DefaultLayout`], and it must not fall through.
#[derive(Debug, PartialEq)]
enum OmoTaskState {
    /// No config here, or one that declares no `task` block: the layer above
    /// still decides.
    Unset,
    /// A `task` block naming a state directory this host can use as-is.
    StateDir(PathBuf),
    /// A `task` block that overrides the layer above but names no usable
    /// `state_dir`, so OmO's default `<project>/.omo/senpi-task` applies.
    DefaultLayout,
}

/// Read OmO's `task` state-directory setting out of one `.omo` directory.
///
/// OmO loads `omo.jsonc` and falls back to `omo.json`
/// (`omo-config-core/src/loader/paths.ts`), both JSONC, so comments and
/// trailing commas have to survive the parse. A file that exists but cannot be
/// parsed is treated as absent rather than as an override, since a syntax error
/// should not silently redirect the scan.
///
/// A relative `state_dir` yields [`OmoTaskState::DefaultLayout`]: OmO resolves
/// it against its own process cwd, which a later tokscale run cannot
/// reconstruct, so the default project layout is safer than guessing a base —
/// but the declaring layer still wins over the one above it.
fn omo_task_state(omo_dir: &Path) -> OmoTaskState {
    for filename in ["omo.jsonc", "omo.json"] {
        let Ok(contents) = std::fs::read_to_string(omo_dir.join(filename)) else {
            continue;
        };
        let Some(config) = crate::opencode_model_name::parse_jsonc(&contents) else {
            continue;
        };
        let Some(task) = config.get("task") else {
            return OmoTaskState::Unset;
        };
        let state_dir = task
            .get("state_dir")
            .and_then(Value::as_str)
            .map(PathBuf::from)
            .filter(|path| path.is_absolute());
        return match state_dir {
            Some(path) => OmoTaskState::StateDir(path),
            None => OmoTaskState::DefaultLayout,
        };
    }
    OmoTaskState::Unset
}

fn senpi_user_state_dir(home_dir: &str) -> Option<PathBuf> {
    match omo_task_state(&Path::new(home_dir).join(".omo")) {
        OmoTaskState::StateDir(path) => Some(path),
        OmoTaskState::DefaultLayout | OmoTaskState::Unset => None,
    }
}

/// The OmO task-children root to scan for one project.
///
/// Mirrors `resolveStateDir()` in OmO's `senpi-task` package,
/// `config.task?.state_dir ?? join(config.project_dir, ".omo", "senpi-task")`,
/// with the children hanging off it as `<state_dir>/children/<task>/sessions/`
/// (`tools/output/transcript/session-dir.ts`). The project's own `.omo` config
/// wins over the user's `~/.omo` one, matching OmO's nearest-config-first merge;
/// tokscale deliberately does not walk the intermediate directories OmO would,
/// because a report spans many workspaces and there is no single current project.
fn senpi_omo_children_root(project_dir: &Path, user_state_dir: Option<&Path>) -> PathBuf {
    let default_layout = || project_dir.join(".omo").join("senpi-task");
    let state_dir = match omo_task_state(&project_dir.join(".omo")) {
        OmoTaskState::StateDir(path) => path,
        // The project declared `task`, so the user layer is already replaced.
        OmoTaskState::DefaultLayout => default_layout(),
        OmoTaskState::Unset => user_state_dir
            .map(PathBuf::from)
            .unwrap_or_else(default_layout),
    };
    state_dir.join("children")
}

/// Discover OmO task-children scan roots from a Senpi sessions tree.
///
/// OmO redirects task child transcripts into project-local
/// `.omo/senpi-task/children/` (#1112), which is only reachable if you know the
/// project root. Senpi's sessions dir has one subdirectory per project
/// (`sessions/<encoded-cwd>/`), but the encoding is lossy — a `-` may be a
/// separator or a literal character — so instead of decoding the name, read the
/// `cwd`s recorded in that subdirectory's session headers. Because the encoding
/// is lossy in both directions, one subdirectory can serve several projects, so
/// every distinct header `cwd` is taken, not just the newest one. Every
/// discovered `<cwd>/.omo/senpi-task/children` that exists on disk becomes a
/// scan root; overlaps with the cwd-derived root are collapsed by the scanner's
/// existing path dedup.
fn discover_senpi_omo_children_roots(
    sessions_root: &Path,
    user_state_dir: Option<&Path>,
) -> Vec<PathBuf> {
    let entries = match std::fs::read_dir(sessions_root) {
        Ok(entries) => entries,
        Err(_) => return Vec::new(),
    };

    let mut roots: Vec<PathBuf> = entries
        .filter_map(|entry| entry.ok())
        // A symlinked per-project directory is still a project directory; the
        // scanner follows those when it walks the sessions tree.
        .filter(|entry| {
            entry
                .file_type()
                .is_ok_and(|kind| kind.is_dir() || (kind.is_symlink() && entry.path().is_dir()))
        })
        .flat_map(|entry| senpi_project_cwds_from_session_dir(&entry.path()))
        // A relative `cwd` (corrupt or hand-edited header) would resolve
        // against the tokscale process cwd and could register an unrelated
        // directory as a scan root.
        .filter(|cwd| cwd.is_absolute())
        .filter_map(|cwd| {
            let children = senpi_omo_children_root(&cwd, user_state_dir);
            children.is_dir().then_some(children)
        })
        .collect();
    roots.sort_unstable();
    roots.dedup();
    roots
}

/// Read every distinct project `cwd` recorded in one per-project Senpi session
/// directory.
///
/// `sessions/<encoded-cwd>` names are lossy — a `-` is either a path separator
/// or a literal character — so two projects can share one directory
/// (`/a/b-c` and `/a/b/c` both encode to `--a-b-c--`), and their transcripts
/// then interleave inside it. Returning only the first header's `cwd` would
/// hide every colliding project but the newest, which is the exact
/// cross-project omission this discovery exists to fix, so all headers are read
/// and the distinct `cwd`s collected.
///
/// Every transcript is read, with no window or cap: any sampling scheme can
/// bury a project whose only header falls outside it, and this discovery exists
/// precisely so that no project is missed. The cost is one `open` plus one
/// `read_line` per transcript — 0.3ms over the real sessions tree measured here
/// (9 projects, 26 transcripts) and ~24us per transcript as the tree grows.
///
/// Only the first line of each candidate is examined: real transcripts always
/// start with the `{"type":"session",...}` header, so a non-header first line
/// means a truncated or foreign file, not a deeper-buried header. Results are
/// sorted so the scan order of the directory does not leak into the output.
fn senpi_project_cwds_from_session_dir(session_dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(session_dir) else {
        return Vec::new();
    };
    let mut cwds: Vec<PathBuf> = Vec::new();
    for entry in entries.filter_map(|entry| entry.ok()) {
        // Same follow-file rule as `scan_directory`: trust the cheap dirent
        // type for regular files and pay a following stat only for symlinks,
        // which the normal scanner counts as transcripts too.
        if !entry
            .file_type()
            .is_ok_and(|kind| kind.is_file() || (kind.is_symlink() && entry.path().is_file()))
        {
            continue;
        }
        let path = entry.path();
        if !path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.ends_with(".jsonl"))
        {
            continue;
        }
        if let Some(cwd) = senpi_session_header_cwd(&path) {
            // A directory holds a handful of distinct projects at most, so a
            // linear membership check beats hashing every path, and streaming
            // the entries avoids materialising one `PathBuf` per transcript.
            if !cwds.contains(&cwd) {
                cwds.push(cwd);
            }
        }
    }
    cwds.sort_unstable();
    cwds
}

/// Parse the `cwd` field from a Senpi session file's header line, if the first
/// line is a session header.
fn senpi_session_header_cwd(path: &Path) -> Option<PathBuf> {
    use std::io::{BufRead, BufReader, Read};

    let file = std::fs::File::open(path).ok()?;
    let mut first_line = String::new();
    BufReader::new(file.take(SENPI_SESSION_HEADER_MAX_BYTES))
        .read_line(&mut first_line)
        .ok()?;

    let header: Value = serde_json::from_str(first_line.trim()).ok()?;
    if header.get("type").and_then(Value::as_str) != Some("session") {
        return None;
    }
    header.get("cwd").and_then(Value::as_str).map(PathBuf::from)
}

/// Discover Hermes profile databases under a Hermes home directory.
///
/// Hermes stores the default profile at `<hermes-home>/state.db` and named
/// profiles at `<hermes-home>/profiles/<profile>/state.db`.
///
/// Data-isolation rule: sibling and default profiles are ONLY discovered when
/// scanning from the *root* Hermes home. When `HERMES_HOME` points at a
/// specific named profile (for example `<root>/profiles/coder`, i.e. its parent
/// directory is `profiles/`), the user has expressed intent to isolate that one
/// profile, so we scan ONLY that profile. We deliberately do NOT climb up to
/// sibling profiles under `<root>/profiles/*` or the default profile at
/// `<root>/state.db`. Auto-discovering (and therefore making uploadable via
/// `tokscale submit`) sibling/default profiles from a profile-scoped
/// `HERMES_HOME` would silently break the isolation boundary the user set up.
/// The active profile's own `state.db` is resolved separately as the primary
/// Hermes database, so this function returns no extra paths in that case.
///
/// `read_dir` keeps profile discovery intentionally shallow: each immediate
/// child of the root home's `profiles/` directory is treated as one profile
/// directory, matching Hermes' profile layout without walking arbitrary user
/// data.
pub(crate) fn discover_hermes_profile_state_dbs(hermes_home: &Path) -> Vec<PathBuf> {
    // Profile-scoped `HERMES_HOME` (parent directory is `profiles/`): isolate to
    // this single profile and perform no sibling/default discovery.
    if hermes_home
        .parent()
        .and_then(Path::file_name)
        .is_some_and(|name| name == "profiles")
    {
        return Vec::new();
    }

    // Root Hermes home: discover every named profile under `profiles/`.
    let mut dbs: Vec<PathBuf> = std::fs::read_dir(hermes_home.join("profiles"))
        .into_iter()
        .flat_map(|entries| entries.filter_map(|entry| entry.ok()))
        .filter_map(|entry| {
            let state_db = entry.path().join("state.db");
            state_db.is_file().then_some(state_db)
        })
        .collect();
    dbs.sort_unstable();
    dbs.dedup();
    dbs
}

/// Candidate Hermes home directories to scan for `state.db` and profiles.
///
/// Resolution order mirrors the Crush discovery's Windows rigor
/// ([`crush_registry_candidates`]):
/// 1. `HERMES_HOME` when set, otherwise `~/.hermes` — the `PathRoot::EnvVar`
///    strategy for [`ClientId::Hermes`].
/// 2. `%LOCALAPPDATA%\hermes` on native Windows (env roots enabled).
/// 3. `<home>/AppData/Local/hermes` — the literal Windows fallback, always
///    appended so it is exercised cross-platform (matching Crush's
///    `AppData/Local` fallback).
///
/// The native Windows roots are only consulted when `HERMES_HOME` is *not* set:
/// an explicit `HERMES_HOME` is authoritative and may be profile-scoped for data
/// isolation, so widening discovery to the default Windows home in that case
/// would reintroduce the isolation leak that the profile-scoping rule prevents.
fn hermes_home_candidates(home_dir: &str, use_env_roots: bool) -> Vec<PathBuf> {
    let mut homes = vec![PathBuf::from(
        ClientId::Hermes
            .data()
            .root
            .resolve_with_env_strategy(home_dir, use_env_roots),
    )];

    let hermes_home_set = use_env_roots
        && std::env::var("HERMES_HOME")
            .map(|value| !value.trim().is_empty())
            .unwrap_or(false);
    if !hermes_home_set {
        if cfg!(target_os = "windows") && use_env_roots {
            if let Some(local_app_data) =
                std::env::var_os("LOCALAPPDATA").filter(|value| !value.is_empty())
            {
                homes.push(PathBuf::from(local_app_data).join("hermes"));
            }
        }
        homes.push(PathBuf::from(home_dir).join("AppData/Local/hermes"));
    }

    homes
}

#[derive(Debug, Deserialize, Default)]
struct CrushProjectList {
    #[serde(default)]
    projects: Vec<Value>,
}

#[derive(Debug, Deserialize)]
struct CrushProject {
    path: String,
    data_dir: String,
}

/// Discover every per-agent OpenClaw transcript database under one agents
/// root: `<agents_root>/<agentId>/agent/openclaw-agent.sqlite`.
///
/// OpenClaw resolves the file as
/// `dirname(<state dir>/state)/agents/<agentId>/agent/openclaw-agent.sqlite`
/// (see `resolveOpenClawAgentSqlitePath` upstream), so relative to the agents
/// root the scan already walks for JSONL transcripts it is a fixed two-level
/// offset. Only the exact basename is accepted: the `-wal`/`-shm` sidecars are
/// read through the main file, and `incognito-openclaw-agent.sqlite` is a
/// lexical sentinel OpenClaw never persists.
///
/// Returns a sorted list so downstream dedup order is deterministic.
pub fn discover_openclaw_agent_dbs(agents_root: &Path) -> Vec<PathBuf> {
    let entries = match std::fs::read_dir(agents_root) {
        Ok(entries) => entries,
        Err(_) => return Vec::new(),
    };

    let mut dbs: Vec<PathBuf> = entries
        .filter_map(|entry| entry.ok())
        .filter_map(|entry| {
            let agent_dir = entry.path();
            // `is_dir` follows symlinks, so a linked agent directory counts.
            if !agent_dir.is_dir() {
                return None;
            }
            let db_path = agent_dir
                .join("agent")
                .join(crate::sessions::openclaw::OPENCLAW_AGENT_DB_FILENAME);
            db_path.is_file().then_some(db_path)
        })
        .collect();

    dbs.sort_unstable();
    dbs
}

/// The existing directories that hold Pi Roam's Pis: `<data dir>/pis`.
///
/// The home-relative data directories of all platforms are checked, so an
/// explicit `--home` works for a copied profile; environment overrides apply
/// only when environment roots are enabled.
pub fn pi_roam_roots(home_dir: &str, use_env_roots: bool) -> Vec<PathBuf> {
    let xdg_data = PathRoot::XdgData.resolve_with_env_strategy(home_dir, use_env_roots);
    let mut data_dirs = vec![
        PathBuf::from(join_native(home_dir, "Library/Application Support/Pi")),
        PathBuf::from(join_native(home_dir, "AppData/Local/Pi")),
        PathBuf::from(join_native(&xdg_data, "pi")),
    ];
    if cfg!(target_os = "windows") && use_env_roots {
        if let Some(local) = std::env::var_os("LOCALAPPDATA").filter(|value| !value.is_empty()) {
            data_dirs.push(PathBuf::from(local).join("Pi"));
        }
    }
    dedup_dbs_by_canonical_path(
        data_dirs
            .into_iter()
            .map(|data_dir| data_dir.join("pis"))
            .filter(|root| root.is_dir()),
    )
}

/// Discover every Pi Roam session store: `<root>/<pi>/workers/<session>/store.sqlite`.
///
/// `<pi>/server/store.sqlite` holds credentials and must never be listed here,
/// so a store that a symlink takes out of its place under `workers` is skipped.
fn discover_pi_roam_stores(home_dir: &str, use_env_roots: bool) -> Vec<PathBuf> {
    let subdirs = |dir: PathBuf| {
        std::fs::read_dir(dir)
            .into_iter()
            .flatten()
            .filter_map(|entry| Some(entry.ok()?.path()))
    };
    let stores = pi_roam_roots(home_dir, use_env_roots)
        .into_iter()
        .flat_map(subdirs)
        .filter(|pi| {
            pi.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(is_pi_roam_name)
        })
        .filter_map(|pi| Some((std::fs::canonicalize(&pi).ok()?, pi)))
        .flat_map(|(real_pi, pi)| {
            subdirs(pi.join("workers")).filter_map(move |session| {
                let store = session.join(crate::sessions::pi_roam::PI_ROAM_STORE_FILENAME);
                let in_place = real_pi.join(store.strip_prefix(&pi).ok()?);
                (store.is_file() && std::fs::canonicalize(&store).ok()? == in_place)
                    .then_some(store)
            })
        });
    dedup_dbs_by_canonical_path(stores)
}

/// Pi Roam's own rule for a Pi's name. It leaves out the copies
/// `pi-roam migrate` keeps beside a Pi (`<pi>.migrating`, `<pi>.pre-reset-<time>`),
/// which would repeat its sessions.
fn is_pi_roam_name(name: &str) -> bool {
    name.len() <= 32
        && name.starts_with(|c: char| c.is_ascii_lowercase() || c.is_ascii_digit())
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '_' | '-'))
}

/// Discover every OpenCode SQLite database under the opencode data dir.
///
/// Matches:
/// - `opencode.db` (default, used by `latest`/`beta` channels or when
///   `OPENCODE_DISABLE_CHANNEL_DB=1` is set)
/// - `opencode-<channel>.db` where `<channel>` is the sanitized channel name
///   opencode bakes into the build (e.g. `stable`, `nightly`). Upstream
///   sanitizes channels with `/[^a-zA-Z0-9._-]/g -> "-"`, so the suffix we
///   accept here mirrors that character class exactly.
///
/// Ignores WAL/SHM sidecar files (`opencode.db-wal`, `opencode.db-shm`, etc.)
/// and anything that does not end in `.db`.
///
/// Returns a sorted, deterministic list for stable downstream behavior.
pub(crate) fn discover_opencode_dbs(data_dir: &Path) -> Vec<PathBuf> {
    let entries = match std::fs::read_dir(data_dir) {
        Ok(entries) => entries,
        Err(_) => return Vec::new(),
    };

    let mut dbs: Vec<PathBuf> = entries
        .filter_map(|entry| entry.ok())
        .filter_map(|entry| {
            let file_type = entry.file_type().ok()?;
            if !file_type.is_file() {
                // Could be a symlink — accept it if it resolves to a file.
                if !entry.path().is_file() {
                    return None;
                }
            }
            let path = entry.path();
            let name = path.file_name()?.to_str()?;
            if !is_opencode_db_filename(name) {
                return None;
            }
            Some(path)
        })
        .collect();

    dbs.sort_unstable();
    dbs
}

/// Returns true if `name` matches the opencode db naming rule:
/// `opencode.db` or `opencode-<channel>.db` with `<channel>` drawn from the
/// same `[a-zA-Z0-9._-]` character class that opencode's `getChannelPath`
/// normalizes to. Sidecar files (`.db-wal`, `.db-shm`, `.db-journal`) are
/// rejected because they do not end in `.db`.
fn is_opencode_db_filename(name: &str) -> bool {
    // Strip the trailing `.db` — reject anything else so WAL/SHM sidecars
    // (e.g. `opencode.db-wal`) are ignored.
    let stem = match name.strip_suffix(".db") {
        Some(stem) => stem,
        None => return false,
    };
    if stem == "opencode" {
        return true;
    }
    let channel = match stem.strip_prefix("opencode-") {
        Some(channel) => channel,
        None => return false,
    };
    if channel.is_empty() {
        return false;
    }
    channel
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// Discover MiMo Code SQLite databases under the given data directory.
///
/// Matches `mimocode.db` and `mimocode-<channel>.db` (channel names
/// sanitized with the same `[a-zA-Z0-9._-]` character class that MiMo
/// Code's `getChannelPath` normalizes to). Ignores WAL/SHM sidecar files.
pub(crate) fn discover_micode_dbs(data_dir: &Path) -> Vec<PathBuf> {
    let entries = match std::fs::read_dir(data_dir) {
        Ok(entries) => entries,
        Err(_) => return Vec::new(),
    };

    let mut dbs: Vec<PathBuf> = entries
        .filter_map(|entry| entry.ok())
        .filter_map(|entry| {
            let file_type = entry.file_type().ok()?;
            if !file_type.is_file() && !entry.path().is_file() {
                return None;
            }
            let path = entry.path();
            let name = path.file_name()?.to_str()?;
            if !is_micode_db_filename(name) {
                return None;
            }
            Some(path)
        })
        .collect();

    dbs.sort_unstable();
    dbs
}

/// Collapse a stream of discovered database paths into a sorted, duplicate-free
/// list, keeping the first spelling seen of any file.
///
/// Two paths that `canonicalize` to the same file (e.g. one scan root is a
/// symlink to another) are treated as one: the row-id dedup fallback in the
/// SQLite parsers namespaces by the *path string*, so scanning a single file
/// under two spellings would otherwise double-count any message that lacks an
/// embedded id. Paths that fail to canonicalize (missing file, permissions)
/// fall back to their literal form, so an identical spelling still dedups.
fn dedup_dbs_by_canonical_path(paths: impl IntoIterator<Item = PathBuf>) -> Vec<PathBuf> {
    let mut seen = HashSet::new();
    let mut dbs = Vec::new();

    for db_path in paths {
        let key = std::fs::canonicalize(&db_path).unwrap_or_else(|_| db_path.clone());
        if seen.insert(key) {
            dbs.push(db_path);
        }
    }

    dbs.sort_unstable();
    dbs
}

/// Discover MiMo Code SQLite databases across several data directories,
/// returning a single sorted list with duplicate files removed.
///
/// MiMo Code can be reached from more than one root (the XDG data dir and
/// orca's hook sandbox), so this unions `discover_micode_dbs` over each
/// directory and collapses duplicates via `dedup_dbs_by_canonical_path`.
pub(crate) fn discover_micode_dbs_in_dirs(dirs: impl IntoIterator<Item = PathBuf>) -> Vec<PathBuf> {
    dedup_dbs_by_canonical_path(dirs.into_iter().flat_map(|dir| discover_micode_dbs(&dir)))
}

/// Discover Orca-managed OpenCode `data/opencode` directories across Orca
/// application-data roots (`managed-data-accounts/opencode/<account-id>/data/opencode`).
fn discover_orca_opencode_data_dirs(home_dir: &str, use_env_roots: bool) -> Vec<PathBuf> {
    let mut data_dirs = Vec::new();
    for orca_dir in orca_app_data_dirs(home_dir, use_env_roots) {
        let Ok(entries) = std::fs::read_dir(join_native_path(
            &orca_dir,
            "managed-data-accounts/opencode",
        )) else {
            continue;
        };
        let mut accounts: Vec<_> = entries
            .flatten()
            .map(|entry| join_native_path(&entry.path(), "data/opencode"))
            .filter(|path| path.is_dir())
            .collect();
        accounts.sort_unstable();
        data_dirs.extend(accounts);
    }
    dedup_dbs_by_canonical_path(data_dirs)
}

/// Discover OpenCode SQLite databases across the primary XDG data dir,
/// Orca-managed account data dirs, and explicit `scanner.opencodeDbPaths`.
///
/// Deduplicates databases by canonical path so symlinked aliases and repeated
/// configurations collapse deterministically.
pub fn discover_all_opencode_dbs(
    home_dir: &str,
    use_env_roots: bool,
    extra_paths: &[PathBuf],
) -> Vec<PathBuf> {
    let orca_data_dirs = discover_orca_opencode_data_dirs(home_dir, use_env_roots);
    discover_opencode_dbs_across_roots(home_dir, use_env_roots, extra_paths, &orca_data_dirs)
}

fn discover_opencode_dbs_across_roots(
    home_dir: &str,
    use_env_roots: bool,
    extra_paths: &[PathBuf],
    orca_data_dirs: &[PathBuf],
) -> Vec<PathBuf> {
    let xdg_data = PathRoot::XdgData.resolve_with_env_strategy(home_dir, use_env_roots);
    let primary = join_native_path(Path::new(&xdg_data), "opencode");
    let mut dbs = dedup_dbs_by_canonical_path(
        std::iter::once(&primary)
            .chain(orca_data_dirs)
            .flat_map(|dir| discover_opencode_dbs(dir)),
    );
    merge_user_opencode_db_paths(&mut dbs, extra_paths);
    dbs.sort_unstable();
    dbs
}

/// Discover Devin CLI `sessions.db` files from the default path and any
/// configured extra scan roots. Extra roots preserve the generic scanner's
/// behavior: a root may be the database itself or a directory containing one
/// or more `sessions.db` files.
fn discover_devin_cli_dbs(roots: impl IntoIterator<Item = PathBuf>) -> Vec<PathBuf> {
    dedup_dbs_by_canonical_path(
        roots
            .into_iter()
            .flat_map(|root| scan_directory(&root.to_string_lossy(), "sessions.db")),
    )
}

fn is_under_devin_sessions_dir(path: &Path) -> bool {
    path.parent()
        .and_then(|session_dir| session_dir.parent())
        .and_then(|grandparent| grandparent.file_name())
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.eq_ignore_ascii_case("sessions"))
}

/// Devin CLI session files found under the configured roots.
struct DevinCliSessionFiles {
    logs: Vec<PathBuf>,
    metas: Vec<PathBuf>,
    /// Entries that exist but could not be listed or inspected. A root that
    /// does not exist is not counted: it simply holds no history.
    unreadable: usize,
}

/// Discover Devin CLI per-session `log.jsonl` and `meta.json` files under
/// `<cli_root>/sessions/<session-id>/` (or explicit extra scan paths pointing
/// at a session directory or file).
fn discover_devin_cli_session_files(
    roots: impl IntoIterator<Item = PathBuf>,
) -> DevinCliSessionFiles {
    let mut logs = Vec::new();
    let mut metas = Vec::new();
    let mut unreadable = 0;

    for root in roots {
        if !root.exists() {
            continue;
        }
        if root.is_file() {
            match root.file_name().and_then(|name| name.to_str()) {
                Some("log.jsonl") => {
                    let sibling_meta = root.with_file_name("meta.json");
                    if sibling_meta.is_file() {
                        metas.push(sibling_meta);
                    }
                    logs.push(root);
                }
                Some("meta.json") => {
                    metas.push(root);
                }
                _ => {}
            }
            continue;
        }

        for entry in WalkDir::new(&root) {
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) => {
                    if error
                        .io_error()
                        .is_none_or(|io| io.kind() != std::io::ErrorKind::NotFound)
                    {
                        unreadable += 1;
                    }
                    continue;
                }
            };
            let path = entry.path();
            let file_type = entry.file_type();
            let is_file = file_type.is_file() || (file_type.is_symlink() && path.is_file());
            if !is_file {
                continue;
            }
            match path.file_name().and_then(|name| name.to_str()) {
                Some("log.jsonl")
                    if is_under_devin_sessions_dir(path)
                        || path.with_file_name("meta.json").is_file() =>
                {
                    logs.push(path.to_path_buf());
                }
                Some("meta.json")
                    if is_under_devin_sessions_dir(path)
                        || path.with_file_name("log.jsonl").is_file() =>
                {
                    metas.push(path.to_path_buf());
                }
                _ => {}
            }
        }
    }

    DevinCliSessionFiles {
        logs: dedup_dbs_by_canonical_path(logs),
        metas: dedup_dbs_by_canonical_path(metas),
        unreadable,
    }
}

/// Discover BB (`get-bb/bb`) `bb.db` SQLite databases.
///
/// Looks in:
/// 1. Primary path from `BB_DATA_DIR` or `~/.bb/bb.db`.
/// 2. Development instances under `~/.bb-dev/*/bb.db`.
/// 3. Configured extra scan roots (both direct files and directories containing `bb.db`).
fn discover_bb_dbs(
    home_dir: &str,
    use_env_roots: bool,
    extra_roots: impl IntoIterator<Item = PathBuf>,
) -> Vec<PathBuf> {
    let mut candidates = Vec::new();

    let default_path = PathBuf::from(
        ClientId::Bb
            .data()
            .resolve_path_with_env_strategy(home_dir, use_env_roots),
    );
    if default_path.is_file() {
        candidates.push(default_path);
    }

    let bb_dev_dir = Path::new(home_dir).join(".bb-dev");
    if bb_dev_dir.is_dir() {
        if let Ok(entries) = std::fs::read_dir(&bb_dev_dir) {
            for entry in entries.flatten() {
                let candidate = entry.path().join("bb.db");
                if candidate.is_file() {
                    candidates.push(candidate);
                }
            }
        }
    }

    for root in extra_roots {
        if root.is_file() {
            candidates.push(root);
        } else if root.is_dir() {
            candidates.extend(scan_directory(&root.to_string_lossy(), "bb.db"));
        }
    }

    dedup_dbs_by_canonical_path(candidates)
}

/// Returns true if `name` matches the MiMo Code db naming rule:
/// `mimocode.db` or `mimocode-<channel>.db`.
fn is_micode_db_filename(name: &str) -> bool {
    let stem = match name.strip_suffix(".db") {
        Some(stem) => stem,
        None => return false,
    };
    if stem == "mimocode" {
        return true;
    }
    let channel = match stem.strip_prefix("mimocode-") {
        Some(channel) => channel,
        None => return false,
    };
    if channel.is_empty() {
        return false;
    }
    channel
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

fn crush_db_path(data_dir: &Path) -> Option<PathBuf> {
    let candidate = data_dir.join("crush.db");
    candidate.is_file().then_some(candidate)
}

fn resolve_crush_data_dir(project: &CrushProject) -> PathBuf {
    let data_dir = PathBuf::from(&project.data_dir);
    if data_dir.is_absolute() {
        data_dir
    } else {
        PathBuf::from(&project.path).join(data_dir)
    }
}

fn scan_crush_registry(registry_path: &Path) -> Vec<CrushDbSource> {
    let registry = match std::fs::read_to_string(registry_path) {
        Ok(contents) => contents,
        Err(_) => return Vec::new(),
    };

    let list: CrushProjectList = match serde_json::from_str(&registry) {
        Ok(list) => list,
        Err(_) => return Vec::new(),
    };

    list.projects
        .into_iter()
        .filter_map(|project| serde_json::from_value::<CrushProject>(project).ok())
        .filter_map(|project| {
            let db_path = crush_db_path(&resolve_crush_data_dir(&project))?;
            let workspace_key = normalize_workspace_key(&project.path);
            let workspace_label = workspace_key.as_deref().and_then(workspace_label_from_key);
            Some(CrushDbSource {
                db_path,
                workspace_key,
                workspace_label,
            })
        })
        .collect()
}

/// Candidate locations for Crush's `projects.json` registry, mirroring
/// Crush's own resolution order (`internal/config/load.go::GlobalConfigData`):
/// `$CRUSH_GLOBAL_DATA` first, then `$XDG_DATA_HOME/crush`, then
/// `%LOCALAPPDATA%\crush` on Windows, then `~/.local/share/crush`.
fn crush_registry_candidates(home_dir: &str, use_env_roots: bool) -> Vec<PathBuf> {
    let mut candidates = Vec::new();

    if use_env_roots {
        if let Some(global_data) =
            std::env::var_os("CRUSH_GLOBAL_DATA").filter(|value| !value.is_empty())
        {
            candidates.push(PathBuf::from(global_data).join("projects.json"));
        }
    }

    candidates.push(PathBuf::from(
        ClientId::Crush
            .data()
            .resolve_path_with_env_strategy(home_dir, use_env_roots),
    ));

    if cfg!(target_os = "windows") && use_env_roots {
        if let Some(local_app_data) =
            std::env::var_os("LOCALAPPDATA").filter(|value| !value.is_empty())
        {
            candidates.push(
                PathBuf::from(local_app_data)
                    .join("crush")
                    .join("projects.json"),
            );
        }
    }
    candidates.push(PathBuf::from(home_dir).join("AppData/Local/crush/projects.json"));

    candidates
}

fn discover_crush_dbs(home_dir: &str, use_env_roots: bool) -> Vec<CrushDbSource> {
    let mut dbs = Vec::new();
    for registry_path in crush_registry_candidates(home_dir, use_env_roots) {
        dbs.extend(scan_crush_registry(&registry_path));
    }
    dbs.sort_by(|a, b| a.db_path.cmp(&b.db_path));
    dbs.dedup_by(|a, b| a.db_path == b.db_path);
    dbs
}

/// Task roots for a VS Code extension beyond the client's declared (Linux
/// `~/.config/Code`) path: macOS `~/Library/Application Support/Code`, Windows
/// `%APPDATA%/Code`, and VS Code Remote's `~/.vscode-server`.
fn additional_vscode_task_roots(
    home_dir: &str,
    use_env_roots: bool,
    extension_id: &str,
) -> Vec<PathBuf> {
    let tasks = format!("User/globalStorage/{extension_id}/tasks");
    let mut roots = vec![PathBuf::from(home_dir)
        .join("Library/Application Support/Code")
        .join(&tasks)];

    if cfg!(target_os = "windows") && use_env_roots {
        if let Some(app_data) = std::env::var_os("APPDATA").filter(|value| !value.is_empty()) {
            roots.push(PathBuf::from(app_data).join("Code").join(&tasks));
        }
    }

    roots.push(
        PathBuf::from(home_dir)
            .join("AppData/Roaming/Code")
            .join(&tasks),
    );
    roots.push(
        PathBuf::from(home_dir)
            .join(".vscode-server/data")
            .join(&tasks),
    );

    roots
}

fn cline_cli_session_roots(home_dir: &str, use_env_roots: bool) -> Vec<PathBuf> {
    let home_fallback = || PathBuf::from(home_dir).join(".cline/data/sessions");

    if !use_env_roots {
        return vec![home_fallback()];
    }

    let non_blank_env_path = |name: &str| {
        std::env::var_os(name)
            .filter(|value| !value.to_string_lossy().trim().is_empty())
            .map(PathBuf::from)
    };

    if let Some(path) = non_blank_env_path("CLINE_SESSION_DATA_DIR") {
        return vec![path];
    }
    if let Some(path) = non_blank_env_path("CLINE_DATA_DIR") {
        return vec![path.join("sessions")];
    }
    if let Some(path) = non_blank_env_path("CLINE_DIR") {
        return vec![path.join("data/sessions")];
    }

    vec![home_fallback()]
}

pub fn devin_desktop_additional_roots(home_dir: &str, use_env_roots: bool) -> Vec<PathBuf> {
    let home = Path::new(home_dir);
    let mut roots = vec![
        join_native_path(home, "Library/Application Support/devin/User/acp-events"),
        join_native_path(home, "Library/Application Support/Devin/User/acp-messages"),
        join_native_path(home, "Library/Application Support/devin/User/acp-messages"),
        join_native_path(home, ".config/Devin/User/acp-events"),
        join_native_path(home, ".config/devin/User/acp-events"),
        join_native_path(home, ".config/Devin/User/acp-messages"),
        join_native_path(home, ".config/devin/User/acp-messages"),
    ];

    if use_env_roots {
        if let Some(xdg_config) =
            std::env::var_os("XDG_CONFIG_HOME").filter(|value| !value.is_empty())
        {
            let xdg_config = PathBuf::from(xdg_config);
            roots.push(join_native_path(&xdg_config, "Devin/User/acp-events"));
            roots.push(join_native_path(&xdg_config, "devin/User/acp-events"));
            roots.push(join_native_path(&xdg_config, "Devin/User/acp-messages"));
            roots.push(join_native_path(&xdg_config, "devin/User/acp-messages"));
        }
    }

    if cfg!(target_os = "windows") && use_env_roots {
        if let Some(app_data) = std::env::var_os("APPDATA").filter(|value| !value.is_empty()) {
            let app_data = PathBuf::from(app_data);
            roots.push(join_native_path(&app_data, "Devin/User/acp-events"));
            roots.push(join_native_path(&app_data, "devin/User/acp-events"));
            roots.push(join_native_path(&app_data, "Devin/User/acp-messages"));
            roots.push(join_native_path(&app_data, "devin/User/acp-messages"));
        }
    }

    roots.push(join_native_path(
        home,
        "AppData/Roaming/Devin/User/acp-events",
    ));
    roots.push(join_native_path(
        home,
        "AppData/Roaming/devin/User/acp-events",
    ));
    roots.push(join_native_path(
        home,
        "AppData/Roaming/Devin/User/acp-messages",
    ));
    roots.push(join_native_path(
        home,
        "AppData/Roaming/devin/User/acp-messages",
    ));

    roots
}

/// Candidate roots for Devin CLI's Windows data directory (`sessions.db` and
/// `sessions/*/log.jsonl`).
///
/// Devin CLI stores its data under `%APPDATA%/devin/cli` on Windows, while the
/// registered `PathRoot::XdgData` path remains the portable default. Keep the
/// home-relative fallback alongside the environment-derived path so tests and
/// explicit home overrides can exercise the same layout without depending on
/// the process user's real AppData directory.
pub fn devin_cli_additional_roots(home_dir: &str, use_env_roots: bool) -> Vec<PathBuf> {
    let mut roots = Vec::new();

    if cfg!(target_os = "windows") && use_env_roots {
        if let Some(app_data) = std::env::var_os("APPDATA").filter(|value| !value.is_empty()) {
            roots.push(join_native_path(&PathBuf::from(app_data), "devin/cli"));
        }
    }

    roots.push(join_native_path(
        Path::new(home_dir),
        "AppData/Roaming/devin/cli",
    ));
    roots
}

fn is_qoder_desktop_user_data_dir_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.starts_with("com.qoder.") || lower.starts_with("com.qodercn.")
}

/// Discover Qoder Desktop's `sessionMigration.sqlite` ledgers across macOS,
/// Windows, and Linux Electron `userData` roots (`com.qoder.*` / `com.qodercn.*`).
///
/// Mirrors how other Desktop clients resolve OS app-data roots so `--home`
/// tests stay isolated from host environment variables (`use_env_roots = false`).
fn discover_qoder_migration_dbs(home_dir: &str, use_env_roots: bool) -> Vec<PathBuf> {
    let home = Path::new(home_dir);
    let mut app_data_roots: Vec<PathBuf> = vec![
        join_native_path(home, "Library/Application Support"),
        join_native_path(home, "AppData/Roaming"),
        join_native_path(home, ".config"),
    ];

    if cfg!(target_os = "windows") && use_env_roots {
        if let Some(app_data) = std::env::var_os("APPDATA").filter(|value| !value.is_empty()) {
            app_data_roots.push(PathBuf::from(app_data));
        }
    }
    if cfg!(all(unix, not(target_os = "macos"))) && use_env_roots {
        if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
        {
            app_data_roots.push(xdg);
        }
    }

    let mut dbs: Vec<PathBuf> = Vec::new();
    let mut seen: HashSet<PathBuf> = HashSet::new();

    for root in app_data_roots {
        let Ok(entries) = std::fs::read_dir(&root) else {
            continue;
        };
        for entry in entries.filter_map(|entry| entry.ok()) {
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            if !is_qoder_desktop_user_data_dir_name(&name) {
                continue;
            }
            let db_path = entry.path().join("sessionMigration.sqlite");
            if !db_path.is_file() {
                continue;
            }
            let canonical = std::fs::canonicalize(&db_path).unwrap_or(db_path);
            if seen.insert(canonical.clone()) {
                // Keep the canonicalized path so SQLite and `-wal` fingerprint
                // checks resolve the same real file when the ledger is a symlink.
                dbs.push(canonical);
            }
        }
    }

    dbs.sort();
    dbs
}

// Goose CLI uses the native roaming directory; Desktop synthesizes APPDATA
// from HOME when it is absent. Keep selection independent of the system lookup
// so both layouts can be tested without fixtures in the real Windows profile.
//
// `desktop_home` is deliberately the raw `HOME`/profile value rather than
// `paths::home_dir()`'s validated redirect: this candidate exists only to
// mirror what Goose Desktop itself computes (`APPDATA = process.env.APPDATA ||
// join(process.env.HOME || os.homedir(), 'AppData', 'Roaming')` in
// `ui/desktop/src/gooseServe.ts`), and Desktop applies no absoluteness check.
// A POSIX-shaped or drive-relative `HOME` therefore reaches this probe, which
// `paths::home_dir` would have rejected (#997). That is safe because the only
// use is a read-only `is_file()` test on a path Goose Desktop would have used:
// nothing is written, and a non-matching candidate is simply skipped.
#[cfg(any(target_os = "windows", test))]
fn discover_goose_windows_db(
    app_data: Option<PathBuf>,
    native_roaming: Option<PathBuf>,
    desktop_home: Option<PathBuf>,
) -> Option<PathBuf> {
    let desktop_roaming = if app_data.is_none() {
        desktop_home.map(|home| home.join("AppData").join("Roaming"))
    } else {
        None
    };
    [app_data.or(native_roaming), desktop_roaming]
        .into_iter()
        .flatten()
        .map(|root| join_native_path(&root, "Block/goose/data/sessions/sessions.db"))
        .find(|db| db.is_file())
}

fn supports_extra_dir_scanning(client_id: ClientId) -> bool {
    // Kilo CLI currently loads a single SQLite DB via `scan_result.kilo_db`
    // Roo/KiloCode require local + remote and server task roots, and Crush
    // discovers SQLite DBs via the project registry rather than scanned file
    // paths. Hermes/Zed profile databases are named consistently enough for
    // `scan_directory` to find them from user-provided roots.
    !matches!(
        client_id,
        ClientId::Kilo | ClientId::Crush | ClientId::Goose
    )
}

fn push_unique_scan_task(
    tasks: &mut Vec<(ClientId, String, &'static str)>,
    seen: &mut HashSet<(ClientId, PathBuf, &'static str)>,
    client_id: ClientId,
    raw_path: impl Into<PathBuf>,
) {
    let raw_path = raw_path.into();
    let pattern = if matches!(client_id, ClientId::MiMoCode | ClientId::MiMoDesktop) {
        // Reject invalid explicit aliases before canonical-root dedup, or an
        // alias.txt listed first could suppress a valid alias.db of the store.
        if raw_path.is_file() && raw_path.extension() != Some(std::ffi::OsStr::new("db")) {
            return;
        }
        "micode-db"
    } else if client_id == ClientId::DevinDesktop {
        "*.ndjson|*.db"
    } else {
        client_id.data().pattern
    };
    push_unique_scan_task_with_pattern(tasks, seen, client_id, raw_path, pattern);
}

fn push_unique_scan_task_with_pattern(
    tasks: &mut Vec<(ClientId, String, &'static str)>,
    seen: &mut HashSet<(ClientId, PathBuf, &'static str)>,
    client_id: ClientId,
    raw_path: impl Into<PathBuf>,
    pattern: &'static str,
) {
    let raw_path = raw_path.into();
    if raw_path.as_os_str().is_empty() {
        return;
    }

    let key = std::fs::canonicalize(&raw_path).unwrap_or_else(|_| raw_path.clone());
    // Grok registers distinct file patterns (`updates.jsonl`, `grok-home-root`,
    // `updates.jsonl|usage.json`, `usage.json`, `unified.jsonl`) that can
    // share one canonical path, so its roots stay unique per pattern. Every
    // other client keeps the one-walk-per-root dedup.
    let pattern_key = if client_id == ClientId::Grok {
        pattern
    } else {
        ""
    };
    if seen.insert((client_id, key, pattern_key)) {
        tasks.push((client_id, raw_path.to_string_lossy().to_string(), pattern));
    }
}

/// Derive the Grok home directory from a scanned root path.
///
/// The primary resolution (`ClientDef::resolve_path_with_env_strategy`) returns
/// `<home>/sessions`, while newer Grok Build releases store per-session usage
/// under `<home>/agent-host/sessions/<id>/usage.json`. A configured alternate
/// root may point at the home itself, its `sessions` or `agent-host`
/// directory, `agent-host/sessions`, `logs/unified.jsonl`, or any nested
/// workspace/session directory.
pub fn grok_home_from_scan_root(path: &Path) -> PathBuf {
    let is_named = |p: &Path, expected: &str| {
        p.file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.eq_ignore_ascii_case(expected))
    };
    // If `path` itself already has Grok home children, keep it instead of
    // climbing to an unrelated ancestor named `sessions` or `agent-host`.
    if path.join("logs").join("unified.jsonl").is_file()
        || path.join("agent-host").is_dir()
        || (!is_named(path, "agent-host") && path.join("sessions").is_dir())
    {
        return path.to_path_buf();
    }
    // Single bottom-up pass so the nearest `sessions`, `agent-host`, or `logs`
    // boundary wins instead of climbing past `agent-host` to an ancestor named
    // `sessions`.
    for ancestor in path.ancestors() {
        if is_named(ancestor, "sessions") {
            if let Some(parent) = ancestor.parent() {
                if is_named(parent, "agent-host")
                    && !parent.join("agent-host").is_dir()
                    && !parent.join("logs").join("unified.jsonl").is_file()
                {
                    if let Some(grok_home) = parent.parent() {
                        return grok_home.to_path_buf();
                    }
                }
                return parent.to_path_buf();
            }
        } else if is_named(ancestor, "agent-host")
            || (is_named(ancestor, "logs")
                && (is_named(path, "unified.jsonl") || ancestor.join("unified.jsonl").is_file()))
        {
            if let Some(grok_home) = ancestor.parent() {
                return grok_home.to_path_buf();
            }
        }
    }
    path.to_path_buf()
}

/// Whether an extra Grok root gets a dedicated `<grok_home>/agent-host/sessions`
/// scan task from `push_grok_scan_tasks`, matching case-insensitive directory
/// names even when the configured root itself does not exist yet. `tokscale
/// clients` uses the same rule, so the paths it lists are the paths scanned.
pub fn grok_extra_root_scans_agent_host_sessions(root: &Path, grok_home: &Path) -> bool {
    let canonical_or_self = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    let canonical_root = canonical_or_self(root);
    let canonical_home = canonical_or_self(grok_home);
    if canonical_root == canonical_home
        || canonical_root == canonical_or_self(&grok_home.join("sessions"))
        || canonical_root == canonical_or_self(&grok_home.join("agent-host"))
    {
        return true;
    }
    root.parent() == Some(grok_home)
        && root
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| {
                name.eq_ignore_ascii_case("sessions") || name.eq_ignore_ascii_case("agent-host")
            })
}

fn is_grok_legacy_sessions_path(root: &Path, grok_home: &Path) -> bool {
    let canonical_or_self = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    let canonical_root = canonical_or_self(root);
    if canonical_root == canonical_or_self(grok_home) {
        return false;
    }
    if canonical_root.starts_with(canonical_or_self(&grok_home.join("sessions"))) {
        return true;
    }
    root.strip_prefix(grok_home)
        .ok()
        .and_then(|rel| rel.components().next())
        .is_some_and(|first| {
            matches!(
                first,
                std::path::Component::Normal(name)
                    if name
                        .to_str()
                        .is_some_and(|s| s.eq_ignore_ascii_case("sessions"))
            )
        })
}

/// Register the multi-source scan tasks for one Grok root.
///
/// A Grok root contributes legacy per-session rollups
/// (`sessions/**/updates.jsonl`), agent-host per-session usage snapshots
/// (`agent-host/sessions/**/usage.json`), and per-inference token breakdowns
/// (`logs/unified.jsonl`). Legacy `<home>/sessions` roots and any nested paths
/// inside them are registered for `updates.jsonl` only, and `<home>` roots use
/// `grok-home-root` to ignore `usage.json` under `<home>/sessions/**`, so Grok
/// 1.x companion `usage.json` files are never parsed as agent-host snapshots.
/// Other `extraScanPaths` roots are registered for `updates.jsonl|usage.json`
/// (skipping any `usage.json` with a sibling `updates.jsonl`), while sibling
/// `<home>/logs/unified.jsonl` and `<home>/agent-host/sessions` tasks are
/// derived via [`grok_home_from_scan_root`].
///
/// Running every Grok root — the resolved primary home and each
/// `scanner.extraScanPaths.grok` entry — through this helper keeps alternate
/// roots on the same multi-source discovery as the primary home.
fn push_grok_scan_tasks(
    tasks: &mut Vec<(ClientId, String, &'static str)>,
    seen: &mut HashSet<(ClientId, PathBuf, &'static str)>,
    root: &Path,
    known_home: Option<&Path>,
) {
    let canonical_or_self = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    let grok_home = known_home
        .map(Path::to_path_buf)
        .unwrap_or_else(|| grok_home_from_scan_root(root));
    let root_pattern = if known_home.is_some() || is_grok_legacy_sessions_path(root, &grok_home) {
        "updates.jsonl"
    } else if canonical_or_self(root) == canonical_or_self(&grok_home) {
        "grok-home-root"
    } else {
        "updates.jsonl|usage.json"
    };
    push_unique_scan_task_with_pattern(tasks, seen, ClientId::Grok, root, root_pattern);
    // Register `<home>/agent-host/sessions` as its own root whenever the
    // configured root names the home, its `sessions`, or its `agent-host`
    // directory. The recursive walk does not follow symlinked child
    // directories and a case-variant root may not exist at all, so relying on
    // the root walk alone would miss usage files that `tokscale clients`
    // reports as scanned. Per-file canonical dedup absorbs any overlap.
    if known_home.is_some() || grok_extra_root_scans_agent_host_sessions(root, &grok_home) {
        push_unique_scan_task_with_pattern(
            tasks,
            seen,
            ClientId::Grok,
            grok_home.join("agent-host").join("sessions"),
            "usage.json",
        );
    }
    push_unique_scan_task_with_pattern(
        tasks,
        seen,
        ClientId::Grok,
        grok_home.join("logs").join("unified.jsonl"),
        "unified.jsonl",
    );
}

/// Read Kimi Desktop's optional relocated Work share directory.
fn kimi_work_share_dir_root(app_data: &Path) -> Option<PathBuf> {
    let config_path = app_data.join("kimi-desktop").join("daimon-storage.json");
    let content = std::fs::read_to_string(config_path).ok()?;
    let config: Value = serde_json::from_str(&content).ok()?;
    let share_dir = config.get("shareDir")?.as_str()?;
    if share_dir.trim().is_empty() {
        return None;
    }

    Some(join_native_path(
        Path::new(share_dir),
        "daimon/runtime/kimi-code/home/sessions",
    ))
}

/// Candidate Kimi Work session roots (Kimi Desktop's embedded daimon runtime).
///
/// The suffix is the fixed on-disk layout of the desktop app. There is no Work
/// build for Linux. On macOS the app-data root is used; on Windows the
/// home-relative root is always included, while the environment-derived root
/// uses a valid `shareDir` or falls back to `%APPDATA%`.
/// The Windows environment root is only consulted when env roots are enabled,
/// matching the Kiro/Cline root helpers.
fn kimi_work_roots(home_dir: &str, use_env_roots: bool) -> Vec<PathBuf> {
    const KIMI_WORK_SUFFIX: &str =
        "kimi-desktop/daimon-share/daimon/runtime/kimi-code/home/sessions";

    if cfg!(target_os = "macos") {
        return vec![PathBuf::from(join_native(
            home_dir,
            &format!("Library/Application Support/{KIMI_WORK_SUFFIX}"),
        ))];
    }
    if cfg!(target_os = "windows") {
        let mut roots = vec![PathBuf::from(join_native(
            home_dir,
            &format!("AppData/Roaming/{KIMI_WORK_SUFFIX}"),
        ))];
        if use_env_roots {
            if let Some(app_data) = std::env::var_os("APPDATA").filter(|value| !value.is_empty()) {
                let app_data = PathBuf::from(app_data);
                roots.push(
                    kimi_work_share_dir_root(&app_data)
                        .unwrap_or_else(|| join_native_path(&app_data, KIMI_WORK_SUFFIX)),
                );
            }
        }
        return roots;
    }

    Vec::new()
}

fn kiro_global_storage_roots(home_dir: &str, use_env_roots: bool) -> Vec<PathBuf> {
    let mut roots = vec![
        PathBuf::from(format!(
            "{}/Library/Application Support/Kiro/User/globalStorage/kiro.kiroagent",
            home_dir
        )),
        PathBuf::from(format!(
            "{}/Library/Application Support/kiro/User/globalStorage/kiro.kiroagent",
            home_dir
        )),
        PathBuf::from(format!(
            "{}/.config/Kiro/User/globalStorage/kiro.kiroagent",
            home_dir
        )),
        PathBuf::from(format!(
            "{}/.config/kiro/User/globalStorage/kiro.kiroagent",
            home_dir
        )),
    ];

    if cfg!(target_os = "windows") {
        if use_env_roots {
            if let Some(app_data) = std::env::var_os("APPDATA").filter(|value| !value.is_empty()) {
                roots.push(PathBuf::from(&app_data).join("Kiro/User/globalStorage/kiro.kiroagent"));
                roots.push(PathBuf::from(&app_data).join("kiro/User/globalStorage/kiro.kiroagent"));
            }
        }

        roots.push(PathBuf::from(format!(
            "{}/AppData/Roaming/Kiro/User/globalStorage/kiro.kiroagent",
            home_dir
        )));
        roots.push(PathBuf::from(format!(
            "{}/AppData/Roaming/kiro/User/globalStorage/kiro.kiroagent",
            home_dir
        )));
    }

    roots
}

/// Merge user-configured OpenCode db paths from [`ScannerSettings`] into the
/// auto-discovered list, in-place.
///
/// Rules:
/// - Non-existent paths are silently skipped so stale config never aborts a
///   scan (the config outlives any single opencode install).
/// - WAL/SHM/journal sidecars are rejected via [`is_opencode_db_filename`].
/// - Duplicates are removed by canonicalized path comparison, so a user who
///   explicitly lists an auto-discovered db in their config does not cause
///   it to be parsed twice.
///
/// Kept as a separate helper so the unit tests can exercise the merge
/// semantics without spinning up a full `scan_all_clients` run.
pub(crate) fn merge_user_opencode_db_paths(discovered: &mut Vec<PathBuf>, extra_paths: &[PathBuf]) {
    if extra_paths.is_empty() {
        return;
    }

    // Build a canonical-path set of what we already have so we can dedup
    // against auto-discovered entries. Fall back to the raw path if
    // canonicalize fails (e.g. on a filesystem that doesn't support it),
    // which preserves the pre-canonicalization behavior without silently
    // dropping entries.
    let mut seen: HashSet<PathBuf> = discovered
        .iter()
        .map(|p| std::fs::canonicalize(p).unwrap_or_else(|_| p.clone()))
        .collect();

    for raw in extra_paths {
        if !raw.is_file() {
            // Stale config or wrong path — silently skip.
            continue;
        }
        let Some(name) = raw.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !is_opencode_db_filename(name) {
            // Reject sidecars (`.db-wal`, `.db-shm`) and anything that does
            // not match the upstream channel-db naming rule.
            continue;
        }
        let canonical = std::fs::canonicalize(raw).unwrap_or_else(|_| raw.clone());
        if seen.insert(canonical) {
            discovered.push(raw.clone());
        }
    }
}

pub(crate) fn discover_copilot_session_state_files(copilot_home: &Path) -> Vec<PathBuf> {
    let session_state_dir = copilot_home.join("session-state");
    let mut files = Vec::new();
    let entries = match std::fs::read_dir(&session_state_dir) {
        Ok(entries) => entries,
        Err(_) => return files,
    };

    for entry in entries.filter_map(Result::ok) {
        let path = entry.path();
        if path.is_dir() {
            let events_path = path.join("events.jsonl");
            if events_path.is_file() {
                files.push(events_path);
            }
        } else if path.is_file() && path.extension().is_some_and(|ext| ext == "jsonl") {
            files.push(path);
        }
    }

    files.sort_unstable();
    files
}

fn discover_copilot_vscode_sessions(home_dir: &str, use_env_roots: bool) -> Vec<PathBuf> {
    let mut roots: Vec<PathBuf> = Vec::new();

    roots.push(PathBuf::from(format!(
        "{}/Library/Application Support/Code/User/workspaceStorage",
        home_dir
    )));
    roots.push(PathBuf::from(format!(
        "{}/.config/Code/User/workspaceStorage",
        home_dir
    )));

    // Chats started in a window with no folder or workspace open live under
    // User/globalStorage/emptyWindowChatSessions/<sessionId>.jsonl — the same
    // patch-log format, stored flat without the per-workspace hash and
    // chatSessions levels. The transient workspaceStorage folder backing such
    // a window is removed when the window closes, so this directory is the
    // only durable record of those requests.
    let mut empty_window_roots: Vec<PathBuf> = Vec::new();
    empty_window_roots.push(PathBuf::from(format!(
        "{}/Library/Application Support/Code/User/globalStorage/emptyWindowChatSessions",
        home_dir
    )));
    empty_window_roots.push(PathBuf::from(format!(
        "{}/.config/Code/User/globalStorage/emptyWindowChatSessions",
        home_dir
    )));

    if cfg!(target_os = "windows") && use_env_roots {
        if let Some(app_data) = std::env::var_os("APPDATA").filter(|v| !v.is_empty()) {
            let app_data = PathBuf::from(app_data);
            roots.push(app_data.join("Code/User/workspaceStorage"));
            empty_window_roots
                .push(app_data.join("Code/User/globalStorage/emptyWindowChatSessions"));
        }
    }
    roots.push(PathBuf::from(home_dir).join("AppData/Roaming/Code/User/workspaceStorage"));
    empty_window_roots.push(
        PathBuf::from(home_dir)
            .join("AppData/Roaming/Code/User/globalStorage/emptyWindowChatSessions"),
    );

    let mut files: Vec<PathBuf> = Vec::new();
    let mut seen: std::collections::HashSet<PathBuf> = std::collections::HashSet::new();

    for workspace_storage in &roots {
        let hash_dirs = match std::fs::read_dir(workspace_storage) {
            Ok(rd) => rd,
            Err(_) => continue,
        };
        for entry in hash_dirs.filter_map(|e| e.ok()) {
            let chat_sessions_dir = entry.path().join("chatSessions");
            if !chat_sessions_dir.is_dir() {
                continue;
            }
            let chat_entries = match std::fs::read_dir(&chat_sessions_dir) {
                Ok(rd) => rd,
                Err(_) => continue,
            };
            for chat_entry in chat_entries.filter_map(|e| e.ok()) {
                let path = chat_entry.path();
                let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
                if !name.ends_with(".jsonl") {
                    continue;
                }
                if !path.is_file() {
                    continue;
                }
                let key = std::fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
                if seen.insert(key) {
                    files.push(path);
                }
            }
        }
    }

    for empty_window_root in &empty_window_roots {
        let entries = match std::fs::read_dir(empty_window_root) {
            Ok(rd) => rd,
            Err(_) => continue,
        };
        for entry in entries.filter_map(|e| e.ok()) {
            let path = entry.path();
            let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if !name.ends_with(".jsonl") {
                continue;
            }
            if !path.is_file() {
                continue;
            }
            let key = std::fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
            if seen.insert(key) {
                files.push(path);
            }
        }
    }

    files.sort_unstable();
    files
}

/// Scan all session client directories in parallel, with user-controlled
/// [`ScannerSettings`] merged in.
///
/// This is the preferred entry point when you have loaded persistent
/// settings (e.g. from `~/.config/tokscale/settings.json`). Thin wrappers
/// [`scan_all_clients_with_env_strategy`] and [`scan_all_clients`] call
/// into this with `ScannerSettings::default()` for callers that don't care
/// about the persistent config.
pub fn scan_all_clients_with_scanner_settings(
    home_dir: &str,
    clients: &[String],
    use_env_roots: bool,
    scanner_settings: &ScannerSettings,
) -> ScanResult {
    scan_all_clients_with_env_strategy_inner(home_dir, clients, use_env_roots, scanner_settings)
}

/// Scan all session client directories in parallel
pub fn scan_all_clients_with_env_strategy(
    home_dir: &str,
    clients: &[String],
    use_env_roots: bool,
) -> ScanResult {
    scan_all_clients_with_scanner_settings(
        home_dir,
        clients,
        use_env_roots,
        &ScannerSettings::default(),
    )
}

/// Keep the V2 copy of a Cherry Studio session file that exists under both
/// transcript roots, filling in the V1-only leftovers. `files` carries the
/// `(is_v2_root, path_relative_to_root, absolute_path)` triples the aggregation
/// pass collects; a same-name session exists in both roots because Cherry
/// Studio migrated the active transcripts to `Data/Agents/.claude/projects`
/// (V2) while the legacy `CherryStudio/.claude/projects` (V1) root keeps the
/// untransferred history. V2 receives new writes, so it wins on a conflict.
fn is_cherrystudio_v2_root(root: &Path) -> bool {
    root.components()
        .rev()
        .zip(["projects", ".claude", "Agents", "Data"])
        .all(|(component, expected)| component.as_os_str().eq_ignore_ascii_case(expected))
        && root.components().count() >= 4
}

fn dedupe_cherrystudio_transcripts(files: Vec<(bool, String, PathBuf)>) -> Vec<PathBuf> {
    let v2_keys: HashSet<&String> = files
        .iter()
        .filter(|(is_v2, _, _)| *is_v2)
        .map(|(_, rel, _)| rel)
        .collect();
    let mut out = Vec::with_capacity(files.len());
    for (is_v2, rel, path) in &files {
        if !is_v2 && v2_keys.contains(rel) {
            continue;
        }
        out.push(path.clone());
    }
    out
}

fn scan_all_clients_with_env_strategy_inner(
    home_dir: &str,
    clients: &[String],
    use_env_roots: bool,
    scanner_settings: &ScannerSettings,
) -> ScanResult {
    let mut result = ScanResult::default();

    let include_all = clients.is_empty();
    let include_synthetic = include_all || clients.iter().any(|s| s == "synthetic");

    let enabled: HashSet<ClientId> = if include_all || include_synthetic {
        ClientId::iter().collect()
    } else {
        clients
            .iter()
            .filter_map(|s| {
                ClientId::from_str(s).or_else(|| {
                    // "9Router" is a gjc-format bridge client overseen by the
                    // 9Router bridge script. Map it to Gjc so the scanner
                    // discovers files under gjc scan roots.
                    if s.eq_ignore_ascii_case("9router") {
                        Some(ClientId::Gjc)
                    } else {
                        None
                    }
                })
            })
            .collect()
    };

    // Desktop ACP filenames need Devin CLI database titles to recover their
    // session/model/workspace metadata, and which CLI session-log rows are new
    // usage depends on what Desktop already reported. Each Devin client reads
    // the other's stores as lookup inputs without enabling its usage output.
    let mut enabled_with_lookups = enabled.clone();
    if enabled.contains(&ClientId::DevinDesktop) || enabled.contains(&ClientId::DevinCli) {
        enabled_with_lookups.extend([ClientId::DevinCli, ClientId::DevinDesktop]);
    }
    // Either MiMo surface can own rows in a store configured for its sibling.
    // Discover both sets of roots; the parse tail still applies the requested
    // surface filter after shared-store deduplication.
    if enabled.contains(&ClientId::MiMoCode) || enabled.contains(&ClientId::MiMoDesktop) {
        enabled_with_lookups.extend([ClientId::MiMoCode, ClientId::MiMoDesktop]);
    }
    // OpenClaw can run Codex app-server against the user's own Codex home
    // (`appServer.homeScope: "user"`), and the rollouts it leaves there are
    // OpenClaw's usage (their `session_meta.originator` names OpenClaw). Treat
    // the Codex roots as lookup inputs for an OpenClaw-only scan: the parse
    // lanes hand those rollouts to the openclaw lane and the client filter
    // drops the rest, so Codex usage is never output unrequested.
    if enabled.contains(&ClientId::OpenClaw) {
        enabled_with_lookups.insert(ClientId::Codex);
    }

    let headless_roots = headless_roots_with_env_strategy(home_dir, use_env_roots);

    // Define scan tasks
    /// Most workers a scan will run, however many cores the machine has.
    /// Directory walks block on the filesystem rather than the CPU, so past a
    /// handful the extra workers park and contend instead of finding files.
    const SCAN_WORKER_CEILING: usize = 4;

    let mut tasks: Vec<(ClientId, String, &str)> = Vec::new();
    let mut seen_scan_roots: HashSet<(ClientId, PathBuf, &'static str)> = HashSet::new();
    let mut devin_cli_roots: Vec<PathBuf> = Vec::new();
    let mut bb_roots: Vec<PathBuf> = Vec::new();
    // Every OpenClaw agents root the scan covers; each is also searched for
    // per-agent SQLite transcript databases once the roots are settled.
    let mut openclaw_agent_roots: Vec<PathBuf> = Vec::new();
    let mut antigravity_cli_extra_parents: Vec<PathBuf> = Vec::new();
    let mut antigravity_extension_extra_parents: Vec<PathBuf> = Vec::new();

    for client_id in &enabled {
        if matches!(
            client_id,
            ClientId::OpenCode
                | ClientId::Codex
                | ClientId::Mcode
                | ClientId::OpenClaw
                | ClientId::RooCode
                | ClientId::KiloCode
                | ClientId::Cline
                | ClientId::Kilo
                | ClientId::Hermes
                | ClientId::Goose
                | ClientId::Zed
                | ClientId::Crush
                | ClientId::Codebuff
                | ClientId::Freebuff
                | ClientId::Kimi
                | ClientId::Gjc
                | ClientId::MiMoCode
                | ClientId::MiMoDesktop
                | ClientId::DevinCli
                | ClientId::Grok
                | ClientId::PrimeAgent
                | ClientId::Proma
                | ClientId::Bb
        ) {
            continue;
        }

        let def = client_id.data();
        let path = def.resolve_path_with_env_strategy(home_dir, use_env_roots);
        push_unique_scan_task(&mut tasks, &mut seen_scan_roots, *client_id, path);
    }

    if enabled.contains(&ClientId::Grok) {
        let grok_sessions = PathBuf::from(
            ClientId::Grok
                .data()
                .resolve_path_with_env_strategy(home_dir, use_env_roots),
        );
        // The resolved path is `<home>/sessions`; pass its parent explicitly so
        // a custom `GROK_HOME` named `agent-host` or `sessions` is never
        // misclassified by the fallback path heuristic.
        push_grok_scan_tasks(
            &mut tasks,
            &mut seen_scan_roots,
            &grok_sessions,
            grok_sessions.parent(),
        );
    }

    for (client_id, path) in extra_scan_paths_for(scanner_settings, &enabled_with_lookups) {
        warn_if_escapes_home(Path::new(home_dir), client_id, &path);
        if client_id == ClientId::Mcode && path.ends_with("v2/sessions") {
            // Only an explicit runtime root opts in. Other paths still hold captures.
            push_unique_scan_task_with_pattern(
                &mut tasks,
                &mut seen_scan_roots,
                client_id,
                path,
                "mcode-runtime",
            );
        } else if client_id == ClientId::Proma {
            for root in crate::sessions::proma::session_roots(&path) {
                push_unique_scan_task(&mut tasks, &mut seen_scan_roots, client_id, root);
            }
        } else if client_id == ClientId::DevinCli {
            devin_cli_roots.push(path);
        } else if client_id == ClientId::Bb {
            bb_roots.push(path);
        } else if client_id == ClientId::Grok {
            push_grok_scan_tasks(&mut tasks, &mut seen_scan_roots, &path, None);
        } else if client_id == ClientId::Senpi {
            let user_state_dir = senpi_user_state_dir(home_dir);
            for child_root in discover_senpi_omo_children_roots(&path, user_state_dir.as_deref()) {
                push_unique_scan_task(
                    &mut tasks,
                    &mut seen_scan_roots,
                    ClientId::Senpi,
                    child_root,
                );
            }
            let sessions_sub = path.join("sessions");
            if sessions_sub.is_dir() {
                for child_root in
                    discover_senpi_omo_children_roots(&sessions_sub, user_state_dir.as_deref())
                {
                    push_unique_scan_task(
                        &mut tasks,
                        &mut seen_scan_roots,
                        ClientId::Senpi,
                        child_root,
                    );
                }
            }
            push_unique_scan_task(&mut tasks, &mut seen_scan_roots, client_id, path);
        } else {
            if client_id == ClientId::OpenClaw {
                openclaw_agent_roots.push(path.clone());
            } else if client_id == ClientId::AntigravityCli {
                if let Some(parent) = antigravity_parent_from_extra_path(&path) {
                    antigravity_cli_extra_parents.push(parent);
                }
            } else if client_id == ClientId::AntigravityExtension {
                if let Some(parent) = antigravity_parent_from_extra_path(&path) {
                    antigravity_extension_extra_parents.push(parent);
                }
            }
            push_unique_scan_task(&mut tasks, &mut seen_scan_roots, client_id, path);
        }
    }

    for (client_id, path) in built_in_extra_scan_paths_for(home_dir, &enabled, use_env_roots) {
        push_unique_scan_task(&mut tasks, &mut seen_scan_roots, client_id, path);
    }

    if enabled.contains(&ClientId::CodeBuddy) {
        let home_path = PathBuf::from(home_dir);
        let mut codebuddy_log_roots = vec![(
            home_path
                .join("AppData")
                .join("Local")
                .join("CodeBuddyExtension")
                .join("Logs"),
            "*.log",
        )];
        let roaming_codebuddy_roots = [
            home_path
                .join("AppData")
                .join("Roaming")
                .join("CodeBuddy CN")
                .join("logs"),
            home_path
                .join("AppData")
                .join("Roaming")
                .join("Code")
                .join("logs"),
        ];
        codebuddy_log_roots.extend(
            roaming_codebuddy_roots
                .into_iter()
                .map(|root| (root, "codebuddy-extension-log")),
        );
        if use_env_roots {
            if let Some(local_app_data) = dirs::data_local_dir() {
                codebuddy_log_roots.push((
                    local_app_data.join("CodeBuddyExtension").join("Logs"),
                    "*.log",
                ));
            }
            if let Some(roaming_app_data) = dirs::config_dir() {
                codebuddy_log_roots.push((
                    roaming_app_data.join("CodeBuddy CN").join("logs"),
                    "codebuddy-extension-log",
                ));
                codebuddy_log_roots.push((
                    roaming_app_data.join("Code").join("logs"),
                    "codebuddy-extension-log",
                ));
            }
        }

        for (log_root, pattern) in codebuddy_log_roots {
            if pattern == "*.log" {
                for root in ["CodeBuddyIDE", "VSCode"] {
                    push_unique_scan_task_with_pattern(
                        &mut tasks,
                        &mut seen_scan_roots,
                        ClientId::CodeBuddy,
                        log_root.join(root),
                        pattern,
                    );
                }
                continue;
            }

            push_unique_scan_task_with_pattern(
                &mut tasks,
                &mut seen_scan_roots,
                ClientId::CodeBuddy,
                log_root,
                pattern,
            );
        }
    }

    if enabled.contains(&ClientId::WorkBuddy) {
        push_unique_scan_task_with_pattern(
            &mut tasks,
            &mut seen_scan_roots,
            ClientId::WorkBuddy,
            PathBuf::from(home_dir).join(".workbuddy/projects"),
            "*.jsonl",
        );
        // WorkBuddy 5.5 ("WorkBuddy AI") moved sessions and `workbuddy.db` to
        // `~/.workbuddy-ai` (#1334). The legacy tree stays scanned above and
        // through the client's own root so upgraded installs keep counting the
        // sessions that never moved.
        push_unique_scan_task_with_pattern(
            &mut tasks,
            &mut seen_scan_roots,
            ClientId::WorkBuddy,
            PathBuf::from(home_dir).join(".workbuddy-ai/projects"),
            "*.jsonl",
        );
        push_unique_scan_task_with_pattern(
            &mut tasks,
            &mut seen_scan_roots,
            ClientId::WorkBuddy,
            PathBuf::from(home_dir).join(".workbuddy-ai"),
            "workbuddy.db",
        );
    }

    // Extra scan directories are part of the caller's environment, so they are
    // intentionally ignored when an explicit --home override disables env roots.
    if use_env_roots {
        let extra_dirs_val = std::env::var("TOKSCALE_EXTRA_DIRS").unwrap_or_default();
        for (client_id, path) in parse_extra_dirs(&extra_dirs_val, &enabled_with_lookups) {
            warn_if_escapes_home(Path::new(home_dir), client_id, &PathBuf::from(&path));
            if client_id == ClientId::DevinCli {
                devin_cli_roots.push(PathBuf::from(path));
            } else if client_id == ClientId::Bb {
                bb_roots.push(PathBuf::from(path));
            } else if client_id == ClientId::Grok {
                push_grok_scan_tasks(&mut tasks, &mut seen_scan_roots, &PathBuf::from(path), None);
            } else {
                let extra_path = PathBuf::from(&path);
                if client_id == ClientId::OpenClaw {
                    openclaw_agent_roots.push(extra_path);
                } else if client_id == ClientId::AntigravityCli {
                    if let Some(parent) = antigravity_parent_from_extra_path(&extra_path) {
                        antigravity_cli_extra_parents.push(parent);
                    }
                } else if client_id == ClientId::AntigravityExtension {
                    if let Some(parent) = antigravity_parent_from_extra_path(&extra_path) {
                        antigravity_extension_extra_parents.push(parent);
                    }
                }
                push_unique_scan_task(&mut tasks, &mut seen_scan_roots, client_id, path);
            }
        }
    }

    if enabled.contains(&ClientId::OpenCode) {
        // OpenCode 1.2+: SQLite database(s) at ~/.local/share/opencode/opencode*.db
        // plus Orca-managed accounts (`<orca>/managed-data-accounts/opencode/<id>/data/opencode`)
        // and user-configured `scanner.opencodeDbPaths`.
        //
        // Merged INSIDE the `enabled.contains(&ClientId::OpenCode)` guard so a
        // request like `tokscale --claude` does not report OpenCode DBs in the
        // OpenCode scan result.
        let orca_data_dirs = discover_orca_opencode_data_dirs(home_dir, use_env_roots);
        result.opencode_dbs = discover_opencode_dbs_across_roots(
            home_dir,
            use_env_roots,
            &scanner_settings.opencode_db_paths,
            &orca_data_dirs,
        );

        // OpenCode legacy: JSON files at ~/.local/share/opencode/storage/message/*/*.json
        let opencode_path = ClientId::OpenCode
            .data()
            .resolve_path_with_env_strategy(home_dir, use_env_roots);
        result.opencode_json_dir = Some(PathBuf::from(&opencode_path));
        push_unique_scan_task(
            &mut tasks,
            &mut seen_scan_roots,
            ClientId::OpenCode,
            opencode_path,
        );
        for orca_data_dir in orca_data_dirs {
            let legacy_json_dir = orca_data_dir.join("storage").join("message");
            if legacy_json_dir.is_dir() {
                push_unique_scan_task(
                    &mut tasks,
                    &mut seen_scan_roots,
                    ClientId::OpenCode,
                    legacy_json_dir,
                );
            }
        }
    }

    // MiMo Code: SQLite database(s). The primary location is the XDG data dir
    // (`~/.local/share/mimocode/mimocode*.db`). MiMo Code driven through orca's
    // hook sandbox additionally writes to
    // `~/Library/Application Support/orca/mimocode-hooks/shared/data/`, and that
    // copy can hold sessions the XDG copy is missing (scanning only XDG then
    // undercounts). Scan both so the totals are the union; the cross-file dedup
    // in the parse loop keys embedded identities independently of surface;
    // cross-surface fork copies with regenerated ids additionally require
    // session-chronology evidence before collapsing.
    //
    // Xiaomi MiMo AI (desktop) shares this engine store; either client id
    // discovering the DBs is enough for the micode parse lane, which re-stamps
    // desktop sessions by `session.version`.
    if enabled.contains(&ClientId::MiMoCode) || enabled.contains(&ClientId::MiMoDesktop) {
        // Derive the primary data dir from the client metadata so the scan path
        // stays in sync with `ClientId::MiMoCode` (XdgData root + `mimocode`)
        // rather than duplicating it here.
        let micode_data_dir = PathBuf::from(
            ClientId::MiMoCode
                .data()
                .resolve_path_with_env_strategy(home_dir, use_env_roots),
        );
        let orca_data_dir = PathBuf::from(format!(
            "{}/Library/Application Support/orca/mimocode-hooks/shared/data",
            home_dir
        ));
        result.micode_dbs = discover_micode_dbs_in_dirs([micode_data_dir, orca_data_dir]);
    }

    if enabled.contains(&ClientId::Kimi) {
        // Legacy Kimi (KIMI CLI): ~/.kimi/sessions/**/wire.jsonl
        let kimi_path = ClientId::Kimi
            .data()
            .resolve_path_with_env_strategy(home_dir, use_env_roots);
        push_unique_scan_task(&mut tasks, &mut seen_scan_roots, ClientId::Kimi, kimi_path);

        // Kimi Code: ~/.kimi-code/sessions/**/wire.jsonl (supports KIMI_CODE_HOME).
        // Blank exports are treated as unset — matching PathRoot::EnvVar — because
        // joining "sessions" onto "" yields the root-level /sessions, which both
        // hides the real sessions and points the walker at an unrelated directory.
        // Non-blank values are passed through verbatim, leading/trailing space
        // included, since a path may legitimately contain it.
        let kimi_code_home = if use_env_roots {
            let configured = std::env::var("KIMI_CODE_HOME").unwrap_or_default();
            if configured.trim().is_empty() {
                join_native(home_dir, ".kimi-code")
            } else {
                configured
            }
        } else {
            join_native(home_dir, ".kimi-code")
        };
        let kimi_code_path = join_native(&kimi_code_home, "sessions");
        push_unique_scan_task(
            &mut tasks,
            &mut seen_scan_roots,
            ClientId::Kimi,
            kimi_code_path,
        );

        // Kimi Work (Kimi Desktop / daimon runtime): same wire.jsonl protocol
        // under the desktop app-data tree; no Work build for Linux.
        for work_root in kimi_work_roots(home_dir, use_env_roots) {
            push_unique_scan_task(&mut tasks, &mut seen_scan_roots, ClientId::Kimi, work_root);
        }
    }

    if enabled_with_lookups.contains(&ClientId::Codex) {
        // Codex: ~/.codex/sessions/**/*.jsonl
        let codex_home = if use_env_roots {
            std::env::var("CODEX_HOME").unwrap_or_else(|_| join_native(home_dir, ".codex"))
        } else {
            join_native(home_dir, ".codex")
        };
        let codex_path = ClientId::Codex
            .data()
            .resolve_path_with_env_strategy(home_dir, use_env_roots);
        push_unique_scan_task(
            &mut tasks,
            &mut seen_scan_roots,
            ClientId::Codex,
            codex_path,
        );

        // Codex archived sessions: ~/.codex/archived_sessions/**/*.jsonl
        let codex_archived_path = join_native(&codex_home, "archived_sessions");
        push_unique_scan_task(
            &mut tasks,
            &mut seen_scan_roots,
            ClientId::Codex,
            codex_archived_path,
        );

        // Codex headless: <headless_root>/codex/*.jsonl
        for root in &headless_roots {
            push_unique_scan_task(
                &mut tasks,
                &mut seen_scan_roots,
                ClientId::Codex,
                root.join("codex"),
            );
        }
    }

    if enabled.contains(&ClientId::Mcode) {
        // MiniMax Code headless streams: <headless_root>/mcode/*.jsonl
        for root in &headless_roots {
            push_unique_scan_task(
                &mut tasks,
                &mut seen_scan_roots,
                ClientId::Mcode,
                root.join("mcode"),
            );
        }
    }

    if enabled.contains(&ClientId::OpenClaw) {
        // OpenClaw: legacy transcripts and published archives are JSONL files
        // under ~/.openclaw/agents/**/*.jsonl*; current OpenClaw keeps live
        // transcripts in ~/.openclaw/agents/<agentId>/agent/openclaw-agent.sqlite.
        // Every agents root feeds both.
        let openclaw_path = ClientId::OpenClaw
            .data()
            .resolve_path_with_env_strategy(home_dir, use_env_roots);
        openclaw_agent_roots.push(PathBuf::from(&openclaw_path));
        push_unique_scan_task(
            &mut tasks,
            &mut seen_scan_roots,
            ClientId::OpenClaw,
            openclaw_path,
        );

        // Legacy paths (Clawd -> Moltbot -> OpenClaw rebrand history)
        for legacy_relative in [".clawdbot/agents", ".moltbot/agents", ".moldbot/agents"] {
            let legacy_path = join_native(home_dir, legacy_relative);
            openclaw_agent_roots.push(PathBuf::from(&legacy_path));
            push_unique_scan_task(
                &mut tasks,
                &mut seen_scan_roots,
                ClientId::OpenClaw,
                legacy_path,
            );
        }
    }

    if enabled.contains(&ClientId::Proma) {
        for relative in [".proma", ".proma-dev"] {
            for path in crate::sessions::proma::session_roots(&PathBuf::from(join_native(
                home_dir, relative,
            ))) {
                push_unique_scan_task(&mut tasks, &mut seen_scan_roots, ClientId::Proma, path);
            }
        }
    }

    if enabled.contains(&ClientId::PrimeAgent) {
        // Prime Agent lets the session directory move independently from its
        // agent directory. Its RLM child session tree is always a sibling of
        // the effective session directory (`dirname(sessions)/session-artifacts`).
        let [sessions, artifacts] =
            prime_agent_session_roots_with_env_strategy(home_dir, use_env_roots);
        push_unique_scan_task_with_pattern(
            &mut tasks,
            &mut seen_scan_roots,
            ClientId::PrimeAgent,
            sessions,
            "prime-agent-session",
        );
        push_unique_scan_task_with_pattern(
            &mut tasks,
            &mut seen_scan_roots,
            ClientId::PrimeAgent,
            artifacts,
            "prime-agent-session",
        );
    }

    if include_synthetic {
        let xdg_data = if use_env_roots {
            std::env::var("XDG_DATA_HOME").unwrap_or_else(|_| join_native(home_dir, ".local/share"))
        } else {
            join_native(home_dir, ".local/share")
        };
        let octofriend_db_path = PathBuf::from(join_native(&xdg_data, "octofriend/sqlite.db"));
        if octofriend_db_path.exists() {
            result.synthetic_db = Some(octofriend_db_path);
        }
    }

    if enabled.contains(&ClientId::RooCode) {
        let local_path = ClientId::RooCode
            .data()
            .resolve_path_with_env_strategy(home_dir, use_env_roots);
        push_unique_scan_task(
            &mut tasks,
            &mut seen_scan_roots,
            ClientId::RooCode,
            local_path,
        );

        for root in
            additional_vscode_task_roots(home_dir, use_env_roots, "rooveterinaryinc.roo-cline")
        {
            push_unique_scan_task(&mut tasks, &mut seen_scan_roots, ClientId::RooCode, root);
        }
    }

    if enabled.contains(&ClientId::KiloCode) {
        let local_path = ClientId::KiloCode
            .data()
            .resolve_path_with_env_strategy(home_dir, use_env_roots);
        push_unique_scan_task(
            &mut tasks,
            &mut seen_scan_roots,
            ClientId::KiloCode,
            local_path,
        );

        for root in additional_vscode_task_roots(home_dir, use_env_roots, "kilocode.kilo-code") {
            push_unique_scan_task(&mut tasks, &mut seen_scan_roots, ClientId::KiloCode, root);
        }
    }

    if enabled.contains(&ClientId::Cline) {
        let local_path = ClientId::Cline
            .data()
            .resolve_path_with_env_strategy(home_dir, use_env_roots);
        push_unique_scan_task(
            &mut tasks,
            &mut seen_scan_roots,
            ClientId::Cline,
            local_path,
        );

        for root in additional_vscode_task_roots(home_dir, use_env_roots, "saoudrizwan.claude-dev")
        {
            push_unique_scan_task(&mut tasks, &mut seen_scan_roots, ClientId::Cline, root);
        }

        for root in cline_cli_session_roots(home_dir, use_env_roots) {
            push_unique_scan_task_with_pattern(
                &mut tasks,
                &mut seen_scan_roots,
                ClientId::Cline,
                root,
                "cline-cli-messages",
            );
        }
    }

    if enabled_with_lookups.contains(&ClientId::DevinDesktop) {
        let local_path = ClientId::DevinDesktop
            .data()
            .resolve_path_with_env_strategy(home_dir, use_env_roots);
        push_unique_scan_task(
            &mut tasks,
            &mut seen_scan_roots,
            ClientId::DevinDesktop,
            local_path,
        );

        for root in devin_desktop_additional_roots(home_dir, use_env_roots) {
            push_unique_scan_task(
                &mut tasks,
                &mut seen_scan_roots,
                ClientId::DevinDesktop,
                root,
            );
        }
    }

    if enabled.contains(&ClientId::Kilo) {
        let kilo_db_path = ClientId::Kilo
            .data()
            .resolve_path_with_env_strategy(home_dir, use_env_roots);
        if std::path::Path::new(&kilo_db_path).exists() {
            result.kilo_db = Some(PathBuf::from(kilo_db_path));
        }
    }

    if enabled.contains(&ClientId::DevinCli) || enabled.contains(&ClientId::DevinDesktop) {
        devin_cli_roots.extend(devin_cli_additional_roots(home_dir, use_env_roots));
        let devin_db_path = PathBuf::from(
            ClientId::DevinCli
                .data()
                .resolve_path_with_env_strategy(home_dir, use_env_roots),
        );
        let mut devin_cli_session_roots = devin_cli_roots.clone();
        if let Some(cli_dir) = devin_db_path.parent() {
            devin_cli_session_roots.push(cli_dir.join("sessions"));
        }
        devin_cli_roots.push(devin_db_path);
        result.devin_dbs = discover_devin_cli_dbs(devin_cli_roots);
        let session_files = discover_devin_cli_session_files(devin_cli_session_roots);
        result.devin_session_logs = session_files.logs;
        result.devin_session_metas = session_files.metas;
        result.devin_session_unreadable = session_files.unreadable;
    }

    if enabled.contains(&ClientId::Bb) {
        result.bb_dbs = discover_bb_dbs(home_dir, use_env_roots, bb_roots);
    }

    if enabled.contains(&ClientId::Qoder) {
        result.qoder_migration_dbs = discover_qoder_migration_dbs(home_dir, use_env_roots);
    }

    if enabled.contains(&ClientId::Hermes) {
        // Scan each candidate Hermes home (primary root plus native Windows
        // fallbacks). The first candidate whose `state.db` exists becomes the
        // primary `hermes_db`; every other default/profile db is collected as an
        // extra path. Profile-scoped homes contribute only their own profile
        // (see `discover_hermes_profile_state_dbs`).
        let mut extra_dbs: Vec<PathBuf> = Vec::new();
        for hermes_home in hermes_home_candidates(home_dir, use_env_roots) {
            let default_db = hermes_home.join("state.db");
            if default_db.is_file() {
                if result.hermes_db.is_none() {
                    result.hermes_db = Some(default_db);
                } else if result.hermes_db.as_ref() != Some(&default_db) {
                    extra_dbs.push(default_db);
                }
            }
            extra_dbs.extend(discover_hermes_profile_state_dbs(&hermes_home));
        }
        extra_dbs.sort_unstable();
        extra_dbs.dedup();
        result.get_mut(ClientId::Hermes).extend(extra_dbs);
    }

    if enabled.contains(&ClientId::Goose) {
        let custom_root = if use_env_roots {
            std::env::var_os("GOOSE_PATH_ROOT")
                .map(PathBuf::from)
                .filter(|path| path.is_absolute())
        } else {
            None
        };
        if let Some(custom_root) = custom_root {
            // Goose treats a valid override as authoritative even before its DB exists.
            let custom_path = custom_root.join("data/sessions/sessions.db");
            if custom_path.is_file() {
                result.goose_db = Some(custom_path);
            }
        } else {
            #[cfg(target_os = "windows")]
            if use_env_roots && result.goose_db.is_none() {
                let app_data = std::env::var_os("APPDATA")
                    .filter(|value| !value.is_empty())
                    .map(PathBuf::from);
                let profile_home = std::env::home_dir();
                // Match Goose's etcetera strategy, not Tokscale's HOME redirect.
                let native_roaming = dirs::data_dir().or_else(|| {
                    profile_home
                        .as_ref()
                        .map(|home| home.join("AppData").join("Roaming"))
                });
                let desktop_home = std::env::var_os("HOME")
                    .filter(|value| !value.is_empty())
                    .map(PathBuf::from)
                    .or(profile_home);
                result.goose_db = discover_goose_windows_db(app_data, native_roaming, desktop_home);
            }
            if !use_env_roots && result.goose_db.is_none() {
                let windows_path = join_native_path(
                    Path::new(home_dir),
                    "AppData/Roaming/Block/goose/data/sessions/sessions.db",
                );
                if windows_path.is_file() {
                    result.goose_db = Some(windows_path);
                }
            }
            if result.goose_db.is_none() {
                let xdg_path = ClientId::Goose
                    .data()
                    .resolve_path_with_env_strategy(home_dir, use_env_roots);
                let xdg = PathBuf::from(xdg_path);
                if xdg.is_file() {
                    result.goose_db = Some(xdg);
                }
            }
            if result.goose_db.is_none() {
                let macos_path = PathBuf::from(format!(
                    "{}/Library/Application Support/goose/sessions/sessions.db",
                    home_dir
                ));
                if macos_path.is_file() {
                    result.goose_db = Some(macos_path);
                }
            }
            if result.goose_db.is_none() {
                let legacy_macos_path = PathBuf::from(format!(
                    "{}/Library/Application Support/Block/goose/sessions/sessions.db",
                    home_dir
                ));
                if legacy_macos_path.is_file() {
                    result.goose_db = Some(legacy_macos_path);
                }
            }
            if result.goose_db.is_none() {
                let legacy_xdg_path = PathBuf::from(format!(
                    "{}/.local/share/Block/goose/sessions/sessions.db",
                    home_dir
                ));
                if legacy_xdg_path.is_file() {
                    result.goose_db = Some(legacy_xdg_path);
                }
            }
        }
    }

    if enabled.contains(&ClientId::Zed) {
        let zed_db_path = ClientId::Zed
            .data()
            .resolve_path_with_env_strategy(home_dir, use_env_roots);
        let xdg = PathBuf::from(zed_db_path);
        if xdg.is_file() {
            result.zed_db = Some(xdg);
        }
        #[cfg(target_os = "macos")]
        if result.zed_db.is_none() {
            let macos_path = PathBuf::from(format!(
                "{}/Library/Application Support/Zed/threads/threads.db",
                home_dir
            ));
            if macos_path.is_file() {
                result.zed_db = Some(macos_path);
            }
        }
        if !use_env_roots && result.zed_db.is_none() {
            let windows_path = PathBuf::from(home_dir).join("AppData/Local/Zed/threads/threads.db");
            if windows_path.is_file() {
                result.zed_db = Some(windows_path);
            }
        }
        #[cfg(target_os = "windows")]
        if use_env_roots && result.zed_db.is_none() {
            if let Some(local_app_data) = dirs::data_local_dir() {
                let windows_path = local_app_data.join("Zed/threads/threads.db");
                if windows_path.is_file() {
                    result.zed_db = Some(windows_path);
                }
            }
        }
    }

    if enabled.contains(&ClientId::Crush) {
        result.crush_dbs = discover_crush_dbs(home_dir, use_env_roots);
    }

    if enabled.contains(&ClientId::Zcode) {
        let zcode_db_path = PathBuf::from(join_native(home_dir, ".zcode/cli/db/db.sqlite"));
        if zcode_db_path.is_file() {
            result.zcode_db = Some(zcode_db_path);
        }
    }

    if enabled.contains(&ClientId::OpenClaw) {
        // Every agents root registered above (default, legacy rebrands, extra
        // roots) can hold per-agent SQLite transcript stores. Dedup by
        // canonical path so a configured root that aliases the default one
        // cannot present the same database twice.
        let mut seen_openclaw_dbs: HashSet<PathBuf> = HashSet::new();
        for root in &openclaw_agent_roots {
            for db_path in discover_openclaw_agent_dbs(root) {
                let key = std::fs::canonicalize(&db_path).unwrap_or_else(|_| db_path.clone());
                if seen_openclaw_dbs.insert(key) {
                    result.openclaw_dbs.push(db_path);
                }
            }
        }
        result.openclaw_dbs.sort_unstable();
    }

    if enabled.contains(&ClientId::Pi) {
        result
            .get_mut(ClientId::Pi)
            .extend(discover_pi_roam_stores(home_dir, use_env_roots));
    }

    if enabled.contains(&ClientId::CherryStudio) {
        let cherry_projects = ClientId::CherryStudio
            .data()
            .resolve_path_with_env_strategy(home_dir, use_env_roots);
        push_unique_scan_task_with_pattern(
            &mut tasks,
            &mut seen_scan_roots,
            ClientId::CherryStudio,
            cherry_projects.clone(),
            "*.jsonl",
        );
        // Cherry Studio V2 moved the Claude Code transcripts under
        // `<config_dir>/CherryStudio/Data/Agents/.claude/projects`; the legacy
        // V1 location keeps the untransferred history. Scan both roots and
        // dedupe by relative path below (V2 wins for same-name sessions).
        let cherry_v2_root = Path::new(&cherry_projects)
            .parent()
            .and_then(Path::parent)
            .map(|base| {
                base.join("Data")
                    .join("Agents")
                    .join(".claude")
                    .join("projects")
            });
        if let Some(cherry_v2) = cherry_v2_root {
            push_unique_scan_task_with_pattern(
                &mut tasks,
                &mut seen_scan_roots,
                ClientId::CherryStudio,
                cherry_v2,
                "*.jsonl",
            );
        }

        // Cherry Studio's own usage ledger holds the invocations its built-in
        // chat surfaces made; those never reach a transcript. Derive the path
        // from the same resolved base as the transcript roots so a redirected
        // home keeps both targets together (see `app_data_follows_home`).
        if let Some(cherry_base) = Path::new(&cherry_projects).parent().and_then(Path::parent) {
            let cherry_db_path = cherry_base.join("Data").join("cherrystudio.sqlite");
            if cherry_db_path.is_file() {
                result.cherrystudio_db = Some(cherry_db_path);
            }
        }
    }

    if enabled.contains(&ClientId::Kiro) {
        let kiro_cli_path = ClientId::Kiro
            .data()
            .resolve_path_with_env_strategy(home_dir, use_env_roots);
        push_unique_scan_task_with_pattern(
            &mut tasks,
            &mut seen_scan_roots,
            ClientId::Kiro,
            kiro_cli_path,
            "*.json",
        );

        for root in kiro_global_storage_roots(home_dir, use_env_roots) {
            push_unique_scan_task_with_pattern(
                &mut tasks,
                &mut seen_scan_roots,
                ClientId::Kiro,
                root,
                "kiro-globalstorage",
            );
        }

        // Kiro IDE (VS Code-based) writes per-workspace sessions under
        // ~/.kiro/sessions/<workspace>/sess_<uuid>/ (session.json + messages.jsonl),
        // NOT the ~/.kiro/sessions/cli/*.json layout the base client path targets.
        // Scan the sessions root and match session.json inside sess_* dirs. This
        // resolves via home_dir on Windows too (Kiro IDE uses ~/.kiro there).
        let kiro_ide_sessions_root = PathBuf::from(join_native(home_dir, ".kiro/sessions"));
        push_unique_scan_task_with_pattern(
            &mut tasks,
            &mut seen_scan_roots,
            ClientId::Kiro,
            kiro_ide_sessions_root,
            "kiro-ide-session",
        );

        let xdg_path = PathBuf::from(join_native(home_dir, ".local/share/kiro-cli/data.sqlite3"));
        if xdg_path.is_file() {
            result.kiro_db = Some(xdg_path);
        }
        if result.kiro_db.is_none() {
            let macos_path = PathBuf::from(format!(
                "{}/Library/Application Support/kiro-cli/data.sqlite3",
                home_dir
            ));
            if macos_path.is_file() {
                result.kiro_db = Some(macos_path);
            }
        }
    }

    if enabled.contains(&ClientId::Codebuff) || enabled.contains(&ClientId::Freebuff) {
        // Codebuff persists per-channel chat history under
        // ~/.config/<channel>/projects/<project>/chats/<chatId>/chat-messages.json.
        // Freebuff is built on the same runtime and shares this exact directory
        // and file layout, so the two clients are fed from a single scan of the
        // same roots and the parsers partition the result. Running the scan
        // whenever either client is enabled lets a freebuff-only filter work
        // without a physical Codebuff install.
        //
        // Root resolution: an override set to a non-empty value (via
        // PathRoot::EnvVar) wins for the client that owns it; otherwise —
        // including when the env var is unset *or* set to an empty/whitespace
        // string — the three known channel roots are walked:
        //   - ~/.config/manicode (primary / legacy name — Codebuff was "Manicode")
        //   - ~/.config/manicode-dev
        //   - ~/.config/manicode-staging
        fn env_override(var: &str, use_env_roots: bool) -> Option<String> {
            if !use_env_roots {
                return None;
            }
            std::env::var(var)
                .ok()
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
        }
        // No `trim_end_matches('/')`: `PathBuf` already collapses a trailing
        // separator, and trimming empties a root of `/` — after which `push`
        // produces a cwd-relative `projects` instead of `/projects`.
        fn manicode_roots(home_dir: &str, override_root: Option<&str>) -> Vec<String> {
            match override_root {
                Some(root) => vec![join_native(root, "projects")],
                None => {
                    let config_dir = join_native(home_dir, ".config");
                    ["manicode", "manicode-dev", "manicode-staging"]
                        .iter()
                        .map(|channel| join_native(&config_dir, &format!("{channel}/projects")))
                        .collect()
                }
            }
        }

        let codebuff_override = env_override("CODEBUFF_DATA_DIR", use_env_roots);
        // Freebuff falls back to the location Codebuff resolves to, not to the
        // default channel roots. The two products share one tree, so
        // CODEBUFF_DATA_DIR redirects it for both; re-deriving the defaults
        // here would re-scan ~/.config/manicode behind a user who deliberately
        // pointed CODEBUFF_DATA_DIR elsewhere, defeating its exclusivity in any
        // run that has both clients enabled.
        let freebuff_override =
            env_override("FREEBUFF_DATA_DIR", use_env_roots).or_else(|| codebuff_override.clone());

        let mut codebuff_roots: Vec<String> = Vec::new();
        if enabled.contains(&ClientId::Codebuff) {
            codebuff_roots.extend(manicode_roots(home_dir, codebuff_override.as_deref()));
        }
        if enabled.contains(&ClientId::Freebuff) {
            codebuff_roots.extend(manicode_roots(home_dir, freebuff_override.as_deref()));
        }

        // `push_unique_scan_task` already dedups by canonicalized path, which
        // collapses the overlap between the two clients' root lists.
        for root in codebuff_roots {
            push_unique_scan_task(&mut tasks, &mut seen_scan_roots, ClientId::Codebuff, root);
        }
    }

    if enabled.contains(&ClientId::Gjc) {
        // gajae-code (gjc) persists sessions as
        // <agent-dir>/sessions/<project-slug>/*.jsonl, with depth-2 per-pass
        // sub-agent children <slug>/<session>/N-*.jsonl. scan_directory's
        // WalkDir + "*.jsonl" suffix match covers both depths.
        //
        // The agent dir is resolved under several env overrides gjc honors,
        // plus the Linux/macOS $XDG_DATA_HOME/gjc redirect (which FLATTENS the
        // `agent/` segment to `<xdg>/gjc/sessions`). Binding note N4: push
        // EVERY resolved root that exists (NOT first-match), letting the
        // cross-directory file dedup collapse overlap — first-match could read
        // a wrong empty root when the XDG redirect is the populated one.
        // Everything is gated on use_env_roots so `--home` disables overrides.
        let mut gjc_roots: Vec<PathBuf> = Vec::new();

        // (1) GJC_CODING_AGENT_DIR/sessions (the PathRoot::EnvVar default also
        // resolves here; existence-gated push + dedup keep it single).
        let agent_dir_root = ClientId::Gjc
            .data()
            .resolve_path_with_env_strategy(home_dir, use_env_roots);
        gjc_roots.push(PathBuf::from(agent_dir_root));

        if use_env_roots {
            // (2) GJC_CONFIG_DIR / PI_CONFIG_DIR joined with agent/sessions.
            for var in ["GJC_CONFIG_DIR", "PI_CONFIG_DIR"] {
                if let Ok(config_dir) = std::env::var(var) {
                    let trimmed = config_dir.trim();
                    if !trimmed.is_empty() {
                        gjc_roots.push(
                            PathBuf::from(trimmed.trim_end_matches('/')).join("agent/sessions"),
                        );
                    }
                }
            }

            // (3) $XDG_DATA_HOME/gjc/sessions — the redirect flattens `agent/`.
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            if let Ok(xdg_data) = std::env::var("XDG_DATA_HOME") {
                let trimmed = xdg_data.trim();
                if !trimmed.is_empty() {
                    gjc_roots
                        .push(PathBuf::from(trimmed.trim_end_matches('/')).join("gjc/sessions"));
                }
            }
        }

        // (4) ~/.gjc/agent/sessions home fallback (always available).
        gjc_roots.push(PathBuf::from(join_native(home_dir, ".gjc/agent/sessions")));

        for root in gjc_roots {
            if root.exists() {
                push_unique_scan_task(&mut tasks, &mut seen_scan_roots, ClientId::Gjc, root);
            }
        }
    }

    // #1153: bound scan parallelism to avoid futex storms on machines with
    // huge log trees. These tasks are blocking directory walks rather than
    // CPU work, so one worker per core leaves most of them parked on the
    // filesystem and contending -- 97 threads in `futex_wait_queue` on the
    // reporter's machine.
    //
    // The ceiling is deliberately a proportion of the machine rather than a
    // constant: a fixed two workers would serialize scanning for every user to
    // fix one user's storm, and scanning is what the whole command spends its
    // time on. Four is enough to keep several disks-worth of walks in flight
    // without the herd.
    let scan = |tasks: Vec<(ClientId, String, &str)>| {
        tasks
            .into_par_iter()
            .map(|(client_id, path, pattern)| {
                // Aside needs a layout- and symlink-aware walk that no
                // `scan_directory` pattern can express; see
                // `scan_aside_accounts` for why its declared pattern is inert.
                let files = if client_id == ClientId::Aside {
                    scan_aside_accounts(Path::new(&path))
                        .into_iter()
                        .map(|path| DiscoveredFile {
                            path,
                            regular_dirent: false,
                        })
                        .collect()
                } else {
                    scan_directory_entries(&path, pattern)
                };
                (client_id, path, files)
            })
            .collect()
    };
    let scan_workers = std::thread::available_parallelism()
        .map_or(2, |cores| cores.get().min(SCAN_WORKER_CEILING));
    let scan_results: Vec<(ClientId, String, Vec<DiscoveredFile>)> =
        match rayon::ThreadPoolBuilder::new()
            .num_threads(scan_workers)
            .thread_name(|i| format!("tokscale-scan-{i}"))
            .build()
        {
            Ok(pool) => pool.install(|| scan(tasks)),
            // A pool that will not build is not worth failing the scan over. The
            // global pool still produces correct results, just with the contention
            // this cap exists to avoid.
            Err(_) => scan(tasks),
        };

    // Aggregate results, deduplicating canonical file paths across overlapping
    // roots while preserving one copy per client. Cherry Studio's V1 and V2
    // roots intentionally retain the same relative transcript names, so defer
    // its path selection until V2 can win over a V1 counterpart.
    let mut seen: HashSet<(ClientId, PathBuf)> = HashSet::new();
    let mut cherry_files: Vec<(bool, String, PathBuf)> = Vec::new();
    let mut canonical_cache = CanonicalPathCache::default();
    for (client_id, root, files) in scan_results {
        for discovered in files {
            if client_id == ClientId::CherryStudio {
                let is_v2 = is_cherrystudio_v2_root(Path::new(&root));
                let rel = discovered
                    .path
                    .strip_prefix(&root)
                    .unwrap_or(&discovered.path)
                    .to_string_lossy()
                    .to_string();
                if !discovered.regular_dirent {
                    canonical_cache.mark_direct(&discovered.path);
                }
                cherry_files.push((is_v2, rel, discovered.path));
            } else {
                let key = canonical_cache.canonicalize_discovered(&discovered);
                if seen.insert((client_id, key)) {
                    result.get_mut(client_id).push(discovered.path);
                }
            }
        }
    }
    // Extra-root tasks distinguish explicitly selected files from recursively
    // discovered engine filenames before this merge. Route both surfaces into
    // the shared SQLite lane and deduplicate aliases against default/orca roots;
    // filtering names again here would discard an explicitly renamed store.
    let mut micode_dbs = std::mem::take(&mut result.micode_dbs);
    for client in [ClientId::MiMoCode, ClientId::MiMoDesktop] {
        micode_dbs.append(result.get_mut(client));
    }
    result.micode_dbs = dedup_dbs_by_canonical_path(micode_dbs);

    for file in dedupe_cherrystudio_transcripts(cherry_files) {
        let key = canonical_cache.canonicalize_known(&file);
        if seen.insert((ClientId::CherryStudio, key)) {
            result.get_mut(ClientId::CherryStudio).push(file);
        }
    }

    // A Codex rollout inside an OpenClaw agent's `codex-home` is OpenClaw's
    // usage by location, and the openclaw lane reads it as such. The Codex
    // roots can overlap that directory — `CODEX_HOME` pointed at it, or an
    // extra Codex scan root inside the agents tree — and the per-client dedup
    // above would then list the same file for both clients, each lane
    // emitting it under its own client. Ownership is decided once, here: a
    // rollout the OpenClaw scan claims never reaches the codex lane.
    if enabled.contains(&ClientId::OpenClaw) && !result.get(ClientId::Codex).is_empty() {
        let openclaw_rollouts: HashSet<PathBuf> = result
            .get(ClientId::OpenClaw)
            .iter()
            .filter(|path| {
                crate::sessions::openclaw::classify_openclaw_jsonl(path)
                    == crate::sessions::openclaw::OpenClawJsonlKind::CodexRollout
            })
            .map(|path| canonical_cache.canonicalize_known(path))
            .collect();
        if !openclaw_rollouts.is_empty() {
            result.get_mut(ClientId::Codex).retain(|path| {
                !openclaw_rollouts.contains(&canonical_cache.canonicalize_known(path))
            });
        }
    }

    if enabled.contains(&ClientId::Copilot) {
        let copilot_home = PathBuf::from(
            ClientId::Copilot
                .data()
                .root
                .resolve_with_env_strategy(home_dir, use_env_roots),
        );
        let desktop_db = copilot_home.join("data.db");
        if desktop_db.is_file() {
            result.copilot_desktop_db = Some(desktop_db);
        }

        let session_store_db = copilot_home.join("session-store.db");
        if session_store_db.is_file() {
            result.copilot_session_store_db = Some(session_store_db);
        }

        result.copilot_session_state_files = discover_copilot_session_state_files(&copilot_home);
        result.copilot_vscode_sessions = discover_copilot_vscode_sessions(home_dir, use_env_roots);

        if let Some(path) = copilot_exporter_path_with_env_strategy(use_env_roots) {
            let key = std::fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
            if path.is_file() && seen.insert((ClientId::Copilot, key)) {
                let copilot_files = result.get_mut(ClientId::Copilot);
                copilot_files.push(path);
                copilot_files.sort_unstable();
            }
        }
    }

    // Cursor writes `usage.json` (current) and, before the JSON switch,
    // `usage.csv` (legacy) into the same cache dir. When both spellings of the
    // same account exist, keep only the JSON so the account is never counted
    // twice.
    prefer_cursor_json_over_csv(result.get_mut(ClientId::Cursor));

    if enabled.contains(&ClientId::Amp) {
        let amp_cache_root = ClientId::Amp
            .data()
            .resolve_path_with_env_strategy(home_dir, use_env_roots);
        prefer_amp_thread_copies(result.get_mut(ClientId::Amp), Path::new(&amp_cache_root));
    }

    // OpenCode's `claude-agent` provider runs the Claude Agent SDK, which also
    // writes Claude Code transcripts. OpenCode owns that usage, so drop the
    // duplicate transcripts. Look the databases up even for a Claude-only scan
    // so `--claude` does not report OpenCode work as Claude Code usage.
    if enabled.contains(&ClientId::Claude) && !result.get(ClientId::Claude).is_empty() {
        let opencode_dbs = if enabled.contains(&ClientId::OpenCode) {
            result.opencode_dbs.clone()
        } else {
            discover_all_opencode_dbs(home_dir, use_env_roots, &scanner_settings.opencode_db_paths)
        };
        crate::sessions::opencode_claude_agent::drop_claimed_claude_paths(
            result.get_mut(ClientId::Claude),
            &opencode_dbs,
        );
    }

    if enabled.contains(&ClientId::AntigravityCli) {
        let mut parent_roots = discover_antigravity_cli_parent_roots(home_dir, use_env_roots);
        parent_roots.extend(antigravity_cli_extra_parents);
        result.antigravity_cli_transcripts = discover_antigravity_transcripts(&parent_roots);
    }

    if enabled.contains(&ClientId::AntigravityExtension) {
        let mut parent_roots = discover_antigravity_extension_parent_roots(home_dir, use_env_roots);
        parent_roots.extend(antigravity_extension_extra_parents);
        result.antigravity_extension_transcripts = discover_antigravity_transcripts(&parent_roots);
    }

    result
}

/// Pick one usable snapshot for each shared Amp thread filename. Read payloads
/// only on collisions, where the thread ID can distinguish unrelated copies.
fn prefer_amp_thread_copies(files: &mut Vec<PathBuf>, cache_root: &Path) {
    use std::cmp::Reverse;

    let mut by_name: HashMap<_, Vec<_>> = HashMap::new();
    for path in files.iter() {
        if let Some(name) = path.file_name() {
            by_name.entry(name).or_default().push(path);
        }
    }

    let mut discarded = HashSet::new();
    for mut copies in by_name.into_values().filter(|copies| copies.len() > 1) {
        copies.sort_by_cached_key(|&path| {
            (
                Reverse(
                    path.metadata()
                        .ok()
                        .and_then(|metadata| metadata.modified().ok()),
                ),
                Reverse(path.starts_with(cache_root)),
                path,
            )
        });

        let preferred = copies[0];
        let mut seen = HashSet::new();
        for path in copies {
            let id = crate::sessions::amp::usable_snapshot_id(path);
            if !id.is_some_and(|id| seen.insert(id)) {
                discarded.insert(path.clone());
            }
        }
        // Leave the preferred path available if every candidate was unreadable
        // during selection. The caller can retry it when it parses the file.
        if seen.is_empty() {
            discarded.remove(preferred);
        }
    }
    files.retain(|path| !discarded.contains(path));
}

/// Drop each Cursor `usage[.account].csv` whose `usage[.account].json` sibling
/// is also present, so an account is parsed from exactly one file.
fn prefer_cursor_json_over_csv(files: &mut Vec<PathBuf>) {
    let json_stems: HashSet<PathBuf> = files
        .iter()
        .filter(|path| {
            path.extension()
                .and_then(|ext| ext.to_str())
                .is_some_and(|ext| ext.eq_ignore_ascii_case("json"))
        })
        .map(|path| path.with_extension(""))
        .collect();

    files.retain(|path| {
        let is_csv = path
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("csv"));
        !(is_csv && json_stems.contains(&path.with_extension("")))
    });
}

pub fn scan_all_clients(home_dir: &str, clients: &[String]) -> ScanResult {
    scan_all_clients_with_env_strategy(home_dir, clients, true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paths::json_path_literal;
    use crate::paths::test_env::EnvGuard;
    use serial_test::serial;
    use std::fs::{self, File};
    use std::io::Write;
    use tempfile::TempDir;

    fn write_db(db: PathBuf) -> PathBuf {
        fs::create_dir_all(db.parent().unwrap()).unwrap();
        File::create(&db).unwrap();
        db
    }

    fn mock_goose_windows_db(roaming: &Path) -> PathBuf {
        write_db(roaming.join("Block/goose/data/sessions/sessions.db"))
    }

    fn scan_goose(home: &Path, use_env_roots: bool) -> Option<PathBuf> {
        scan_all_clients_with_env_strategy(home.to_str().unwrap(), &["goose".into()], use_env_roots)
            .goose_db
    }

    #[test]
    #[serial]
    fn test_scan_goose_explicit_home_ignores_host_roots() {
        let home = TempDir::new().unwrap();
        let host = TempDir::new().unwrap();
        let root = home.path();
        let custom = host.path().join("custom");
        let host_xdg = host.path().join("xdg");
        let host_appdata = host.path().join("appdata");
        write_db(custom.join("data/sessions/sessions.db"));
        write_db(host_xdg.join("goose/sessions/sessions.db"));
        mock_goose_windows_db(&host_appdata);
        let appdata_db = mock_goose_windows_db(&root.join("AppData/Roaming"));
        let xdg_db = write_db(root.join(".local/share/goose/sessions/sessions.db"));
        let mut env = EnvGuard::capture(&["GOOSE_PATH_ROOT", "XDG_DATA_HOME", "APPDATA", "HOME"]);
        env.set("GOOSE_PATH_ROOT", &custom);
        env.set("XDG_DATA_HOME", &host_xdg);
        env.set("APPDATA", &host_appdata);
        let scan = || scan_goose(root, false);
        assert_eq!(scan(), Some(appdata_db.clone()), "prefers supplied AppData");
        fs::remove_file(&appdata_db).unwrap();
        assert_eq!(scan(), Some(xdg_db.clone()), "falls back to supplied XDG");
        fs::remove_file(xdg_db).unwrap();
        assert_eq!(scan(), None, "does not fall back to host roots");
        #[cfg(target_os = "windows")]
        {
            mock_goose_windows_db(&host.path().join("desktop/AppData/Roaming"));
            env.remove("APPDATA");
            env.set("HOME", host.path().join("desktop"));
            assert_eq!(scan(), None, "--home ignores a Desktop HOME database");
        }
    }

    #[cfg(target_os = "windows")]
    #[test]
    #[serial]
    fn test_scan_goose_prefers_native_windows_database_to_legacy() {
        let home = TempDir::new().unwrap();
        let root = home.path();
        let app_data = root.join("appdata");
        let native_db = mock_goose_windows_db(&app_data);
        write_db(root.join("xdg/goose/sessions/sessions.db"));
        let mut env = EnvGuard::capture(&["GOOSE_PATH_ROOT", "XDG_DATA_HOME", "APPDATA"]);
        env.remove("GOOSE_PATH_ROOT");
        env.set("XDG_DATA_HOME", root.join("xdg"));
        env.set("APPDATA", &app_data);
        let scan = || scan_goose(root, true);
        assert_eq!(scan().as_ref(), Some(&native_db), "native beats stale XDG");
    }

    #[test]
    #[serial]
    fn test_scan_goose_preserves_compatibility_database_precedence() {
        let home = TempDir::new().unwrap();
        let root = home.path();
        let empty_appdata = root.join("empty-appdata");
        fs::create_dir_all(&empty_appdata).unwrap();
        let mut env = EnvGuard::capture(&["GOOSE_PATH_ROOT", "XDG_DATA_HOME", "APPDATA"]);
        env.remove("GOOSE_PATH_ROOT");
        env.set("XDG_DATA_HOME", root.join("xdg"));
        env.set("APPDATA", &empty_appdata);
        let scan = || scan_goose(root, true);
        let dbs = [
            "xdg/goose/sessions/sessions.db",
            "Library/Application Support/goose/sessions/sessions.db",
            "Library/Application Support/Block/goose/sessions/sessions.db",
            ".local/share/Block/goose/sessions/sessions.db",
        ]
        .map(|rel| write_db(root.join(rel)));
        for db in &dbs {
            assert_eq!(scan().as_ref(), Some(db), "legacy databases stay in order");
            fs::remove_file(db).unwrap();
        }
        assert_eq!(scan(), None, "legacy chain ends empty");
    }

    #[test]
    #[serial]
    fn test_scan_goose_path_root_is_absolute_and_authoritative() {
        let cwd = std::env::current_dir().unwrap();
        let home = TempDir::new_in(&cwd).unwrap();
        let root = home.path();
        let custom = root.join("custom");
        let custom_db = write_db(custom.join("data/sessions/sessions.db"));
        let xdg_db = write_db(root.join("xdg/goose/sessions/sessions.db"));
        let native_db = mock_goose_windows_db(&root.join("appdata"));
        let mut env = EnvGuard::capture(&["GOOSE_PATH_ROOT", "XDG_DATA_HOME", "APPDATA"]);
        env.set("XDG_DATA_HOME", root.join("xdg"));
        env.set("APPDATA", root.join("appdata"));
        env.set("GOOSE_PATH_ROOT", &custom);
        let scan = || scan_goose(root, true);
        assert_eq!(scan(), Some(custom_db.clone()), "absolute override used");
        fs::remove_file(&custom_db).unwrap();
        assert_eq!(scan(), None, "override does not fall through");
        File::create(&custom_db).unwrap();
        let fallback = if cfg!(target_os = "windows") {
            native_db
        } else {
            xdg_db
        };
        env.set("GOOSE_PATH_ROOT", custom.strip_prefix(&cwd).unwrap());
        assert_eq!(scan(), Some(fallback.clone()), "relative override ignored");
        env.set("GOOSE_PATH_ROOT", format!(" {}", custom.display()));
        assert_eq!(scan(), Some(fallback), "leading space is not trimmed");
    }

    #[test]
    #[serial]
    fn test_goose_windows_db_prefers_appdata_then_native_then_desktop() {
        let dir = TempDir::new().unwrap();
        let app_data = dir.path().join("appdata");
        let native = dir.path().join("native");
        let desktop = dir.path().join("desktop");
        let native_db = mock_goose_windows_db(&native);
        let desktop_db = mock_goose_windows_db(&desktop.join("AppData/Roaming"));
        assert_eq!(
            discover_goose_windows_db(
                Some(app_data.clone()),
                Some(native.clone()),
                Some(desktop.clone()),
            ),
            None,
            "APPDATA without a database hides native and Desktop"
        );
        let app_db = mock_goose_windows_db(&app_data);
        assert_eq!(
            discover_goose_windows_db(Some(app_data), Some(native.clone()), Some(desktop.clone())),
            Some(app_db),
            "APPDATA database is selected alone"
        );
        assert_eq!(
            discover_goose_windows_db(None, Some(native.clone()), Some(desktop.clone())),
            Some(native_db.clone()),
            "native wins when both databases exist"
        );
        fs::remove_file(&native_db).unwrap();
        assert_eq!(
            discover_goose_windows_db(None, Some(native), Some(desktop)),
            Some(desktop_db),
            "Desktop is used when native has no database"
        );
        // Keep the path cwd-relative; canonicalizing it would not exercise relative HOME.
        let cwd = std::env::current_dir().unwrap();
        let rel_dir = TempDir::new_in(&cwd).unwrap();
        mock_goose_windows_db(&rel_dir.path().join("AppData/Roaming"));
        let relative_home = rel_dir.path().strip_prefix(&cwd).unwrap().to_path_buf();
        assert_eq!(
            discover_goose_windows_db(None, None, Some(relative_home.clone())),
            Some(relative_home.join("AppData/Roaming/Block/goose/data/sessions/sessions.db")),
            "relative HOME resolves the Desktop database"
        );
    }

    #[cfg(windows)]
    #[test]
    #[serial]
    fn test_goose_windows_db_paths_use_native_separators() {
        // `Path::join` only normalizes the junction, so a `/`-joined relative
        // literal survives untouched on Windows and yields a mixed-separator
        // path (#1048). `goose_db` reaches `clients --json` and the canonical
        // dedup keys, so both Goose Windows joins must be native throughout.
        let dir = TempDir::new().unwrap();
        let native = dir.path().join("native");
        mock_goose_windows_db(&native);
        let discovered = discover_goose_windows_db(None, Some(native), None)
            .expect("the native database must be discovered");
        assert!(
            !discovered.to_string_lossy().contains('/'),
            "discovered Windows database must not contain non-native separators: {}",
            discovered.display()
        );

        let home = TempDir::new().unwrap();
        let root = home.path();
        mock_goose_windows_db(&root.join("AppData/Roaming"));
        let supplied = scan_goose(root, false).expect("the supplied-home database must be found");
        assert!(
            !supplied.to_string_lossy().contains('/'),
            "supplied-home database must not contain non-native separators: {}",
            supplied.display()
        );
    }

    #[cfg(not(target_os = "windows"))]
    #[test]
    #[serial]
    fn test_scan_goose_does_not_follow_windows_appdata_off_windows() {
        let home = TempDir::new().unwrap();
        let root = home.path();
        mock_goose_windows_db(&root.join("appdata"));
        mock_goose_windows_db(&root.join("AppData/Roaming"));
        let mut env = EnvGuard::capture(&["GOOSE_PATH_ROOT", "XDG_DATA_HOME", "APPDATA"]);
        env.remove("GOOSE_PATH_ROOT");
        env.set("XDG_DATA_HOME", root.join("xdg"));
        env.set("APPDATA", root.join("appdata"));
        assert_eq!(scan_goose(root, true), None, "ignores AppData off Windows");
    }

    fn scan_without_extra_dirs(home_dir: &str, clients: &[String]) -> ScanResult {
        let mut extra = EnvGuard::capture(&["TOKSCALE_EXTRA_DIRS", "TOKSCALE_HEADLESS_DIR"]);
        extra.remove("TOKSCALE_EXTRA_DIRS");
        extra.remove("TOKSCALE_HEADLESS_DIR");
        scan_all_clients(home_dir, clients)
    }

    fn senpi_test_env_guard() -> EnvGuard {
        let mut env = EnvGuard::capture(&[
            "SENPI_CODING_AGENT_DIR",
            "SENPI_CODING_AGENT_SESSION_DIR",
            "OMO_CODING_AGENT_DIR",
            "OMO_CODING_AGENT_SESSION_DIR",
        ]);
        env.remove("SENPI_CODING_AGENT_DIR");
        env.remove("SENPI_CODING_AGENT_SESSION_DIR");
        env.remove("OMO_CODING_AGENT_DIR");
        env.remove("OMO_CODING_AGENT_SESSION_DIR");
        env
    }

    fn restore_env(var: &str, previous: Option<String>) {
        match previous {
            Some(value) => unsafe { std::env::set_var(var, value) },
            None => unsafe { std::env::remove_var(var) },
        }
    }

    fn restore_current_dir(previous: &Path) {
        std::env::set_current_dir(previous).unwrap();
    }

    struct CurrentDirGuard(PathBuf);

    impl CurrentDirGuard {
        fn set(path: &Path) -> Self {
            let previous = std::env::current_dir().unwrap();
            std::env::set_current_dir(path).unwrap();
            Self(previous)
        }
    }

    impl Drop for CurrentDirGuard {
        fn drop(&mut self) {
            std::env::set_current_dir(&self.0).unwrap();
        }
    }

    fn setup_mock_copilot_dir(home: &Path) {
        let sessions_dir = home.join(".copilot/otel");
        fs::create_dir_all(&sessions_dir).unwrap();
        let file_path = sessions_dir.join("copilot.jsonl");
        let mut file = File::create(file_path).unwrap();
        writeln!(file, "{{\"type\":\"span\",\"name\":\"chat gpt-5.4-mini\"}}").unwrap();
    }

    #[test]
    #[serial]
    fn test_env_guard_restores_after_unwind() {
        const KEY: &str = "TOKSCALE_SCANNER_ENV_GUARD_SELF_CHECK";
        let mut outer = EnvGuard::capture(&[KEY]);
        outer.set(KEY, "before");
        let result = std::panic::catch_unwind(|| {
            let mut inner = EnvGuard::capture(&[KEY]);
            inner.set(KEY, "during");
            panic!("exercise EnvGuard unwinding");
        });
        assert!(result.is_err());
        assert_eq!(std::env::var_os(KEY), Some("before".into()));
    }

    #[test]
    fn test_scan_result_total_files() {
        let mut result = ScanResult::default();
        result
            .get_mut(ClientId::OpenCode)
            .push(PathBuf::from("a.json"));
        result
            .get_mut(ClientId::OpenCode)
            .push(PathBuf::from("b.json"));
        result
            .get_mut(ClientId::Claude)
            .push(PathBuf::from("c.jsonl"));
        result
            .get_mut(ClientId::Gemini)
            .push(PathBuf::from("d.json"));
        result.get_mut(ClientId::Pi).push(PathBuf::from("e.jsonl"));
        assert_eq!(result.total_files(), 5);
    }

    #[test]
    fn test_scan_result_all_files() {
        let mut result = ScanResult::default();
        result
            .get_mut(ClientId::OpenCode)
            .push(PathBuf::from("a.json"));
        result
            .get_mut(ClientId::Claude)
            .push(PathBuf::from("b.jsonl"));
        result
            .get_mut(ClientId::Codex)
            .push(PathBuf::from("c.jsonl"));
        result
            .get_mut(ClientId::Gemini)
            .push(PathBuf::from("d.json"));
        result
            .get_mut(ClientId::Cursor)
            .push(PathBuf::from("e.csv"));
        result.get_mut(ClientId::Pi).push(PathBuf::from("f.jsonl"));

        let all = result.all_files();
        assert_eq!(all.len(), 6);
        assert_eq!(all[0], (ClientId::OpenCode, PathBuf::from("a.json")));
        assert_eq!(all[1], (ClientId::Claude, PathBuf::from("b.jsonl")));
        assert_eq!(all[2], (ClientId::Codex, PathBuf::from("c.jsonl")));
        assert_eq!(all[3], (ClientId::Cursor, PathBuf::from("e.csv")));
        assert_eq!(all[4], (ClientId::Gemini, PathBuf::from("d.json")));
        assert_eq!(all[5], (ClientId::Pi, PathBuf::from("f.jsonl")));
    }

    #[test]
    fn test_scan_result_empty() {
        let result = ScanResult::default();
        assert_eq!(result.total_files(), 0);
        assert!(result.all_files().is_empty());
    }

    #[test]
    fn test_overlapping_roots_do_not_suppress_independent_clients() {
        let dir = TempDir::new().unwrap();
        let session = dir.path().join("shared.jsonl");
        File::create(&session).unwrap();
        let mut settings = ScannerSettings::default();
        settings
            .extra_scan_paths
            .insert("pi".to_string(), vec![dir.path().to_path_buf()]);
        settings
            .extra_scan_paths
            .insert("senpi".to_string(), vec![dir.path().to_path_buf()]);

        let result = scan_all_clients_with_scanner_settings(
            dir.path().to_str().unwrap(),
            &["pi".to_string(), "senpi".to_string()],
            false,
            &settings,
        );

        assert_eq!(
            result.get(ClientId::Pi).as_slice(),
            std::slice::from_ref(&session)
        );
        assert_eq!(
            result.get(ClientId::Senpi).as_slice(),
            std::slice::from_ref(&session)
        );
        assert_eq!(result.all_files().len(), 2);
    }

    #[test]
    fn test_client_id_equality() {
        assert_eq!(ClientId::OpenCode, ClientId::OpenCode);
        assert_ne!(ClientId::OpenCode, ClientId::Claude);
    }

    #[test]
    fn test_scan_directory_json_pattern() {
        let dir = TempDir::new().unwrap();
        let path = dir.path();

        // Create test files
        File::create(path.join("test1.json")).unwrap();
        File::create(path.join("test2.json")).unwrap();
        File::create(path.join("data.txt")).unwrap();
        File::create(path.join("other.jsonl")).unwrap();

        let json_files = scan_directory(path.to_str().unwrap(), "*.json");
        assert_eq!(json_files.len(), 2);
        assert!(json_files.iter().all(|p| p.extension().unwrap() == "json"));
    }

    #[test]
    fn test_scan_directory_json_or_jsonl_pattern() {
        let dir = TempDir::new().unwrap();
        let path = dir.path();

        File::create(path.join("session.json")).unwrap();
        File::create(path.join("session.jsonl")).unwrap();
        File::create(path.join("session.txt")).unwrap();

        let session_files = scan_directory(path.to_str().unwrap(), "*.json|*.jsonl");
        assert_eq!(session_files.len(), 2);
        assert_eq!(
            session_files
                .iter()
                .map(|path| path.file_name().unwrap().to_str().unwrap())
                .collect::<Vec<_>>(),
            vec!["session.json", "session.jsonl"]
        );
    }

    #[test]
    fn test_scan_directory_jsonl_pattern() {
        let dir = TempDir::new().unwrap();
        let path = dir.path();

        File::create(path.join("session.jsonl")).unwrap();
        File::create(path.join("log.jsonl")).unwrap();
        File::create(path.join("data.json")).unwrap();

        let jsonl_files = scan_directory(path.to_str().unwrap(), "*.jsonl");
        assert_eq!(jsonl_files.len(), 2);
        assert!(jsonl_files
            .iter()
            .all(|p| p.extension().unwrap() == "jsonl"));
    }

    #[test]
    fn test_scan_directory_log_pattern() {
        let dir = TempDir::new().unwrap();
        let path = dir.path();

        File::create(path.join("ide.log")).unwrap();
        File::create(path.join("vscode.log")).unwrap();
        File::create(path.join("session.jsonl")).unwrap();

        let log_files = scan_directory(path.to_str().unwrap(), "*.log");
        assert_eq!(log_files.len(), 2);
        assert!(log_files.iter().all(|p| p.extension().unwrap() == "log"));
    }

    /// VS Code nests extension logs several levels below the root it is
    /// scanned from: `logs/<timestamp>/window<N>/exthost/<publisher>.<ext>/`.
    /// Pruning has to survive that descent -- the CodeBuddy directory is never
    /// a direct child of the scan root, so a filter that only admits
    /// directories named after the extension prunes the timestamp level and
    /// finds nothing at all.
    #[test]
    fn test_scan_directory_finds_codebuddy_logs_below_the_vscode_log_tree() {
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        let codebuddy = root
            .join("20260823T075801")
            .join("window1")
            .join("exthost")
            .join("Tencent-Cloud.coding-copilot");
        fs::create_dir_all(&codebuddy).unwrap();
        File::create(codebuddy.join("CodeBuddy.log")).unwrap();

        let found = scan_directory(root.to_str().unwrap(), "codebuddy-extension-log");

        assert_eq!(
            found,
            vec![codebuddy.join("CodeBuddy.log")],
            "the extension log must survive the timestamp and window levels"
        );
    }

    /// The point of the pruning: the sibling extension directories under
    /// `exthost` are the bulk of the tree (34,598 entries on the #1153
    /// reporter's machine) and none of them can contain CodeBuddy logs.
    #[test]
    fn test_scan_directory_skips_unrelated_extension_logs() {
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        let exthost = root.join("20260823T075801").join("window1").join("exthost");

        let codebuddy = exthost.join("Tencent-Cloud.coding-copilot");
        fs::create_dir_all(&codebuddy).unwrap();
        File::create(codebuddy.join("CodeBuddy.log")).unwrap();

        for noisy in [
            "ms-python.python",
            "rust-lang.rust-analyzer",
            "vscodevim.vim",
        ] {
            let other = exthost.join(noisy);
            fs::create_dir_all(&other).unwrap();
            File::create(other.join("extension.log")).unwrap();
        }

        let found = scan_directory(root.to_str().unwrap(), "codebuddy-extension-log");

        assert_eq!(found, vec![codebuddy.join("CodeBuddy.log")]);
    }

    #[test]
    #[serial]
    fn test_scan_all_clients_discovers_nested_lmstudio_logs() {
        let mut env = EnvGuard::capture(&["LM_STUDIO_HOME"]);
        env.remove("LM_STUDIO_HOME");
        let dir = TempDir::new().unwrap();
        let home = dir.path();
        let monthly_logs = home.join(".lmstudio/server-logs/2026-07");
        fs::create_dir_all(&monthly_logs).unwrap();
        let expected = monthly_logs.join("2026-07-09.log");
        File::create(&expected).unwrap();
        File::create(monthly_logs.join("ignore.txt")).unwrap();

        let result = scan_all_clients_with_env_strategy(
            home.to_str().unwrap(),
            &["lmstudio".to_string()],
            false,
        );

        assert_eq!(
            result.get(ClientId::LmStudio).as_slice(),
            std::slice::from_ref(&expected)
        );
        assert_eq!(result.total_files(), 1);
    }

    #[test]
    #[serial]
    fn test_scan_all_clients_discovers_unsloth_database() {
        let mut env = EnvGuard::capture(&["UNSLOTH_STUDIO_HOME"]);
        env.remove("UNSLOTH_STUDIO_HOME");
        let dir = TempDir::new().unwrap();
        let home = dir.path();
        let studio_root = home.join(".unsloth/studio");
        fs::create_dir_all(&studio_root).unwrap();
        let expected = studio_root.join("studio.db");
        File::create(&expected).unwrap();
        File::create(studio_root.join("studio.db-wal")).unwrap();

        let result = scan_all_clients_with_env_strategy(
            home.to_str().unwrap(),
            &["unsloth".to_string()],
            false,
        );

        assert_eq!(
            result.get(ClientId::Unsloth).as_slice(),
            std::slice::from_ref(&expected)
        );
        assert_eq!(result.total_files(), 1);
    }

    #[test]
    #[serial]
    fn test_scan_all_clients_honors_unsloth_studio_home() {
        let dir = TempDir::new().unwrap();
        let studio_root = dir.path().join("custom-studio");
        fs::create_dir_all(&studio_root).unwrap();
        let expected = studio_root.join("studio.db");
        File::create(&expected).unwrap();
        let mut env = EnvGuard::capture(&["UNSLOTH_STUDIO_HOME"]);
        env.set("UNSLOTH_STUDIO_HOME", studio_root.to_str().unwrap());

        let result = scan_all_clients_with_env_strategy(
            dir.path().to_str().unwrap(),
            &["unsloth".to_string()],
            true,
        );

        assert_eq!(
            result.get(ClientId::Unsloth).as_slice(),
            std::slice::from_ref(&expected)
        );
        assert_eq!(result.total_files(), 1);
    }

    #[test]
    #[serial]
    fn test_scan_all_clients_discovers_hindsight_usage_files() {
        let mut env = EnvGuard::capture(&["HINDSIGHT_HOME"]);
        env.remove("HINDSIGHT_HOME");
        let dir = TempDir::new().unwrap();
        let home = dir.path();
        let usage_root = home.join(".hindsight/usage");
        fs::create_dir_all(&usage_root).unwrap();
        let expected = usage_root.join("2026-09.jsonl");
        File::create(&expected).unwrap();
        File::create(usage_root.join("ignore.txt")).unwrap();

        let result = scan_all_clients_with_env_strategy(
            home.to_str().unwrap(),
            &["hindsight".to_string()],
            false,
        );

        assert_eq!(
            result.get(ClientId::Hindsight).as_slice(),
            std::slice::from_ref(&expected)
        );
        assert_eq!(result.total_files(), 1);
    }

    #[test]
    #[serial]
    fn test_scan_all_clients_honors_hindsight_home() {
        let dir = TempDir::new().unwrap();
        let custom_root = dir.path().join("custom-hindsight");
        let usage_root = custom_root.join("usage");
        fs::create_dir_all(&usage_root).unwrap();
        let expected = usage_root.join("2026-09.jsonl");
        File::create(&expected).unwrap();
        let mut env = EnvGuard::capture(&["HINDSIGHT_HOME"]);
        env.set("HINDSIGHT_HOME", custom_root.to_str().unwrap());

        let result = scan_all_clients_with_env_strategy(
            dir.path().to_str().unwrap(),
            &["hindsight".to_string()],
            true,
        );

        assert_eq!(
            result.get(ClientId::Hindsight).as_slice(),
            std::slice::from_ref(&expected)
        );
        assert_eq!(result.total_files(), 1);
    }

    #[test]
    #[serial]
    fn test_empryo_scan_follows_producer_override_and_keeps_explicit_home_isolated() {
        let dir = TempDir::new().unwrap();
        let home = dir.path().join("scan-home");
        let redirect = dir.path().join("producer-env-root");
        let (var, redirected_root, fallback_root) = if cfg!(windows) {
            (
                "LOCALAPPDATA",
                redirect.join("Empryo/usage"),
                home.join("AppData/Local/Empryo/usage"),
            )
        } else {
            (
                "EMPRYO_HOME",
                redirect.join(".empryo/usage"),
                home.join(".empryo/usage"),
            )
        };
        fs::create_dir_all(&redirected_root).unwrap();
        fs::create_dir_all(&fallback_root).unwrap();
        let redirected = redirected_root.join("usage-2026-11.jsonl");
        let fallback = fallback_root.join("usage-2026-10.jsonl");
        File::create(&redirected).unwrap();
        File::create(&fallback).unwrap();

        let mut env = EnvGuard::capture(&[var]);
        let scan = |use_env_roots| {
            scan_all_clients_with_env_strategy(
                home.to_str().unwrap(),
                &["empryo".into()],
                use_env_roots,
            )
        };
        env.set(var, redirect);
        assert_eq!(scan(true).get(ClientId::Empryo), &[redirected]);
        assert_eq!(
            scan(false).get(ClientId::Empryo),
            std::slice::from_ref(&fallback)
        );

        env.set(var, "relative/not-a-producer-root");
        if cfg!(windows) {
            let os_home = dirs::home_dir().unwrap_or(home.clone());
            let resolved = ClientId::Empryo.data().resolve_path(home.to_str().unwrap());
            assert_eq!(
                PathBuf::from(resolved),
                join_native_path(&os_home, "AppData/Local/Empryo/usage")
            );
        } else {
            assert_eq!(scan(true).get(ClientId::Empryo), &[fallback]);
        }
    }

    #[test]
    fn test_scan_all_clients_discovers_empryo_usage_ledger() {
        let dir = TempDir::new().unwrap();
        let home = dir.path();
        let usage_root = home.join(if cfg!(windows) {
            "AppData/Local/Empryo/usage"
        } else {
            ".empryo/usage"
        });
        fs::create_dir_all(&usage_root).unwrap();
        let expected = usage_root.join("usage-2026-11.jsonl");
        File::create(&expected).unwrap();
        File::create(usage_root.join("usage-2026-10.jsonl")).unwrap();
        // Empryo keeps non-usage files beside the ledger (`anon-id.json`,
        // `workspace-usage.json` and so on), which must not be admitted.
        File::create(usage_root.join("workspace-usage.json")).unwrap();
        File::create(usage_root.join("usage-2026-11.jsonl.tmp")).unwrap();

        let result = scan_all_clients_with_env_strategy(
            home.to_str().unwrap(),
            &["empryo".to_string()],
            false,
        );

        let mut found = result.get(ClientId::Empryo).as_slice().to_vec();
        found.sort();
        assert_eq!(found.len(), 2);
        assert!(found.contains(&expected));
        assert!(found.contains(&usage_root.join("usage-2026-10.jsonl")));
    }

    #[test]
    fn test_scan_directory_workbuddy_db_pattern() {
        let dir = TempDir::new().unwrap();
        let path = dir.path();

        File::create(path.join("workbuddy.db")).unwrap();
        File::create(path.join("workbuddy.db-wal")).unwrap();
        File::create(path.join("workbuddy.db-shm")).unwrap();

        let db_files = scan_directory(path.to_str().unwrap(), "workbuddy.db");

        assert_eq!(db_files, vec![path.join("workbuddy.db")]);
    }

    #[test]
    fn test_scan_directory_updates_jsonl_pattern() {
        let dir = TempDir::new().unwrap();
        let path = dir.path();
        let session_dir = path.join("workspace/session-1");
        fs::create_dir_all(&session_dir).unwrap();

        File::create(session_dir.join("updates.jsonl")).unwrap();
        File::create(session_dir.join("events.jsonl")).unwrap();
        File::create(session_dir.join("updates.json")).unwrap();

        let updates_files = scan_directory(path.to_str().unwrap(), "updates.jsonl");
        assert_eq!(updates_files.len(), 1);
        assert!(updates_files[0].ends_with("updates.jsonl"));
    }

    #[test]
    fn test_scan_directory_session_pattern() {
        let dir = TempDir::new().unwrap();
        let path = dir.path();

        File::create(path.join("session-001.json")).unwrap();
        File::create(path.join("session-abc.json")).unwrap();
        File::create(path.join("other.json")).unwrap();
        File::create(path.join("session.json")).unwrap(); // Shouldn't match

        let session_files = scan_directory(path.to_str().unwrap(), "session-*.json");
        assert_eq!(session_files.len(), 2);
        assert!(session_files.iter().all(|p| {
            let name = p.file_name().unwrap().to_str().unwrap();
            name.starts_with("session-") && name.ends_with(".json")
        }));
    }

    #[test]
    fn test_scan_directory_ui_messages_pattern() {
        let dir = TempDir::new().unwrap();
        let path = dir.path();

        let tasks = path.join("tasks");
        fs::create_dir_all(tasks.join("task-a")).unwrap();
        fs::create_dir_all(tasks.join("task-b")).unwrap();
        fs::create_dir_all(tasks.join("task-c")).unwrap();

        File::create(tasks.join("task-a").join("ui_messages.json")).unwrap();
        File::create(tasks.join("task-b").join("ui_messages.json")).unwrap();
        File::create(tasks.join("task-c").join("api_conversation_history.json")).unwrap();

        let files = scan_directory(path.to_str().unwrap(), "ui_messages.json");
        assert_eq!(files.len(), 2);
        assert!(files.iter().all(|p| {
            p.file_name()
                .and_then(|name| name.to_str())
                .unwrap_or_default()
                == "ui_messages.json"
        }));
    }

    #[test]
    fn test_scan_directory_dsh_session_log() {
        let dir = TempDir::new().unwrap();
        let path = dir.path();

        // DeepSeek Harness layout: sessions/<encoded-cwd>/<session-id>/session.jsonl.zstd
        let session_dir = path
            .join("sessions")
            .join("--E-Code-proj--")
            .join("session-abc-123");
        fs::create_dir_all(&session_dir).unwrap();
        File::create(session_dir.join("session.jsonl.zstd")).unwrap();

        // `compression: none` writes the same rows to `session.jsonl`; a
        // second session directory covers that spelling.
        let plain_dir = path
            .join("sessions")
            .join("--E-Code-proj--")
            .join("session-def-456");
        fs::create_dir_all(&plain_dir).unwrap();
        File::create(plain_dir.join("session.jsonl")).unwrap();

        // Current DSH versions the on-disk format in the file name
        // (`session.v<N>.jsonl[.zstd]`).
        let versioned_dir = path
            .join("sessions")
            .join("--E-Code-proj--")
            .join("session-ghi-789");
        fs::create_dir_all(&versioned_dir).unwrap();
        File::create(versioned_dir.join("session.v3.jsonl.zstd")).unwrap();

        let versioned_plain_dir = path
            .join("sessions")
            .join("--E-Code-proj--")
            .join("session-jkl-012");
        fs::create_dir_all(&versioned_plain_dir).unwrap();
        File::create(versioned_plain_dir.join("session.v3.jsonl")).unwrap();

        // Non-matching siblings must be excluded: other zstd files, a
        // non-numeric version segment, and any differently named file.
        File::create(path.join("sessions").join("other.jsonl.zstd")).unwrap();
        File::create(path.join("sessions").join("session.vX.jsonl.zstd")).unwrap();
        File::create(path.join("sessions").join("unrelated.txt")).unwrap();

        let files = scan_directory(path.to_str().unwrap(), "dsh-session-log");
        let names: Vec<&str> = files
            .iter()
            .filter_map(|file| file.file_name().and_then(|name| name.to_str()))
            .collect();
        // Byte-lexical path order: session-abc-123 < session-def-456 <
        // session-ghi-789 < session-jkl-012.
        assert_eq!(
            names,
            vec![
                "session.jsonl.zstd",
                "session.jsonl",
                "session.v3.jsonl.zstd",
                "session.v3.jsonl",
            ]
        );
    }

    #[test]
    fn test_scan_directory_cline_cli_messages_pattern() {
        let dir = TempDir::new().unwrap();
        let path = dir.path();

        File::create(path.join("session.messages.json")).unwrap();
        File::create(path.join("session.json")).unwrap();
        File::create(path.join("session.messages.jsonl")).unwrap();

        let files = scan_directory(path.to_str().unwrap(), "cline-cli-messages");
        assert_eq!(files, vec![path.join("session.messages.json")]);
    }

    #[test]
    fn test_scan_directory_nested() {
        let dir = TempDir::new().unwrap();
        let path = dir.path();

        // Create nested structure
        let sub1 = path.join("project1");
        let sub2 = path.join("project2");
        fs::create_dir_all(&sub1).unwrap();
        fs::create_dir_all(&sub2).unwrap();

        File::create(sub1.join("session.json")).unwrap();
        File::create(sub2.join("session.json")).unwrap();
        File::create(path.join("root.json")).unwrap();

        let files = scan_directory(path.to_str().unwrap(), "*.json");
        assert_eq!(files.len(), 3);
    }

    #[test]
    fn test_scan_directory_csv_pattern() {
        let dir = TempDir::new().unwrap();
        let path = dir.path();

        File::create(path.join("usage.csv")).unwrap();
        File::create(path.join("data.csv")).unwrap();
        File::create(path.join("other.json")).unwrap();

        let csv_files = scan_directory(path.to_str().unwrap(), "*.csv");
        assert_eq!(csv_files.len(), 2);
        assert!(csv_files.iter().all(|p| p.extension().unwrap() == "csv"));
    }

    #[test]
    fn test_scan_directory_usage_json_pattern() {
        let dir = TempDir::new().unwrap();
        let path = dir.path();
        let archive = path.join("archive");
        fs::create_dir_all(&archive).unwrap();

        File::create(path.join("usage.json")).unwrap();
        File::create(path.join("usage.account.json")).unwrap();
        File::create(path.join("usage.backup-20240601.json")).unwrap();
        File::create(path.join("other.json")).unwrap();
        File::create(archive.join("usage.json")).unwrap();

        let usage_files = scan_directory(path.to_str().unwrap(), "usage*.json");
        let names: Vec<_> = usage_files
            .iter()
            .map(|path| path.file_name().unwrap().to_str().unwrap())
            .collect();

        assert_eq!(names, vec!["usage.account.json", "usage.json"]);
    }

    #[test]
    fn test_scan_directory_cursor_combined_pattern_matches_json_and_csv() {
        let dir = TempDir::new().unwrap();
        let path = dir.path();
        let archive = path.join("archive");
        fs::create_dir_all(&archive).unwrap();

        File::create(path.join("usage.json")).unwrap();
        File::create(path.join("usage.csv")).unwrap();
        File::create(path.join("usage.team-a.json")).unwrap();
        File::create(path.join("usage.team-b.csv")).unwrap();
        File::create(path.join("usage.backup-20240601.csv")).unwrap();
        File::create(path.join("other.json")).unwrap();
        File::create(archive.join("usage.json")).unwrap();

        let usage_files = scan_directory(path.to_str().unwrap(), "usage*.json|usage*.csv");
        let mut names: Vec<_> = usage_files
            .iter()
            .map(|path| path.file_name().unwrap().to_str().unwrap().to_string())
            .collect();
        names.sort();

        assert_eq!(
            names,
            vec![
                "usage.csv".to_string(),
                "usage.json".to_string(),
                "usage.team-a.json".to_string(),
                "usage.team-b.csv".to_string(),
            ]
        );
    }

    fn write_amp_test_copy(path: &Path, id: Option<&str>, cache_read: i64, age: u64) {
        use std::time::{Duration, UNIX_EPOCH};

        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let payload = serde_json::json!({
            "id": id,
            "created": 1_770_000_000_000i64,
            "messages": [{
                "role": "assistant",
                "messageId": 2,
                "usage": {
                    "model": "claude-sonnet-4-0",
                    "inputTokens": 8,
                    "outputTokens": 5,
                    "cacheReadInputTokens": cache_read,
                },
            }],
        });
        let mut file = File::create(path).unwrap();
        write!(file, "{payload}").unwrap();
        file.set_times(
            fs::FileTimes::new()
                .set_modified(UNIX_EPOCH + Duration::from_secs(1_770_000_000 + age)),
        )
        .unwrap();
    }

    #[test]
    fn amp_scan_counts_newest_native_or_cached_copy_once() {
        let home = TempDir::new().unwrap();
        let home_dir = home.path().to_str().unwrap();
        let cache_dir = PathBuf::from(
            ClientId::Amp
                .data()
                .resolve_path_with_env_strategy(home_dir, false),
        );
        let native = home.path().join(".local/share/amp/threads/T-shared.json");
        let cached = cache_dir.join("T-shared.json");
        let other = cache_dir.join("T-independent.json");
        write_amp_test_copy(&other, Some("T-independent"), 0, 0);

        for (native_age, cache_age, expected, tokens) in [
            (2, 1, &native, 13),
            (1, 2, &cached, 22),
            (2, 2, &cached, 22),
        ] {
            write_amp_test_copy(&native, Some("T-shared"), 0, native_age);
            write_amp_test_copy(&cached, Some("T-shared"), 9, cache_age);
            let scan = scan_all_clients_with_env_strategy(home_dir, &["amp".into()], false);
            assert_eq!(scan.get(ClientId::Amp).len(), 2);
            assert!(scan.get(ClientId::Amp).contains(&other));
            assert!(scan.get(ClientId::Amp).contains(expected));
            let shared_tokens: i64 = scan
                .get(ClientId::Amp)
                .iter()
                .flat_map(|path| crate::sessions::amp::parse_amp_file(path))
                .filter(|message| message.session_id == "T-shared")
                .map(|message| message.tokens.total())
                .sum();
            assert_eq!(shared_tokens, tokens);
        }
    }

    #[test]
    fn amp_scan_resolves_extra_roots_in_either_order() {
        let home = TempDir::new().unwrap();
        let one = home.path().join("one");
        let two = home.path().join("two");
        let older = one.join("T-shared.json");
        let newer = two.join("T-shared.json");
        // An old file without a payload ID falls back to its filename.
        write_amp_test_copy(&older, None, 9, 1);

        for roots in [vec![one.clone(), two.clone()], vec![two, one]] {
            let settings = ScannerSettings {
                extra_scan_paths: BTreeMap::from([("amp".to_string(), roots)]),
                ..Default::default()
            };
            let scan = || {
                scan_all_clients_with_scanner_settings(
                    home.path().to_str().unwrap(),
                    &["amp".into()],
                    false,
                    &settings,
                )
            };
            write_amp_test_copy(&newer, Some("T-shared"), 0, 2);
            assert_eq!(scan().get(ClientId::Amp), std::slice::from_ref(&newer));
            write_amp_test_copy(&newer, Some("T-shared"), 0, 1);
            assert_eq!(scan().get(ClientId::Amp), std::slice::from_ref(&older));
            write_amp_test_copy(&newer, Some("T-other-thread"), 0, 2);
            assert_eq!(scan().get(ClientId::Amp).len(), 2);

            // A newer truncated or metadata-only file must leave usable usage available.
            for invalid in [r#"{"id":"T-shared","messages":["#, r#"{"id":"T-shared"}"#] {
                fs::write(&newer, invalid).unwrap();
                assert_eq!(scan().get(ClientId::Amp), std::slice::from_ref(&older));
            }

            // A complete thread with no messages can still be the preferred snapshot.
            fs::write(&newer, r#"{"id":"T-shared","messages":[]}"#).unwrap();
            assert_eq!(scan().get(ClientId::Amp), std::slice::from_ref(&newer));
        }
    }

    #[test]
    fn test_prefer_cursor_json_over_csv_drops_csv_siblings_only() {
        let dir = TempDir::new().unwrap();
        let path = dir.path();

        // usage.json + usage.csv (same account) -> csv dropped.
        // usage.team-a.json + usage.team-a.csv -> csv dropped.
        // usage.team-b.csv alone -> kept (no json sibling).
        let mut files = vec![
            path.join("usage.json"),
            path.join("usage.csv"),
            path.join("usage.team-a.json"),
            path.join("usage.team-a.csv"),
            path.join("usage.team-b.csv"),
        ];

        prefer_cursor_json_over_csv(&mut files);
        let mut names: Vec<_> = files
            .iter()
            .map(|p| p.file_name().unwrap().to_str().unwrap().to_string())
            .collect();
        names.sort();

        assert_eq!(
            names,
            vec![
                "usage.json".to_string(),
                "usage.team-a.json".to_string(),
                "usage.team-b.csv".to_string(),
            ]
        );
    }

    #[test]
    fn test_scan_directory_kiro_globalstorage_pattern() {
        let dir = TempDir::new().unwrap();
        let path = dir.path();

        let root = path.join("Library/Application Support/Kiro/User/globalStorage/kiro.kiroagent");
        let workspace = root.join("workspace-a");
        fs::create_dir_all(&workspace).unwrap();
        File::create(workspace.join("execution.chat")).unwrap();
        File::create(workspace.join("session.json")).unwrap();
        File::create(workspace.join("execution")).unwrap();
        File::create(workspace.join("index.sqlite")).unwrap();

        let files = scan_directory(root.to_str().unwrap(), "kiro-globalstorage");
        let names: Vec<_> = files
            .iter()
            .map(|path| path.file_name().unwrap().to_str().unwrap())
            .collect();

        assert_eq!(names, vec!["execution", "execution.chat", "session.json"]);
    }

    #[test]
    fn test_scan_directory_kiro_ide_session_pattern() {
        let dir = TempDir::new().unwrap();
        let sessions_root = dir.path().join(".kiro/sessions");

        // IDE layout: <workspace>/sess_<uuid>/{session.json,messages.jsonl}.
        let sess_dir = sessions_root.join("workspace-a/sess_02f1c107");
        fs::create_dir_all(&sess_dir).unwrap();
        File::create(sess_dir.join("session.json")).unwrap();
        File::create(sess_dir.join("messages.jsonl")).unwrap();

        // CLI layout under the same tree must NOT be matched by this pattern
        // (it is scanned separately as *.json), and a stray session.json outside
        // a sess_* dir must be ignored.
        let cli_dir = sessions_root.join("cli");
        fs::create_dir_all(&cli_dir).unwrap();
        File::create(cli_dir.join("session-001.json")).unwrap();
        File::create(sessions_root.join("workspace-a/session.json")).unwrap();

        let files = scan_directory(sessions_root.to_str().unwrap(), "kiro-ide-session");
        let names: Vec<_> = files
            .iter()
            .map(|path| {
                path.parent()
                    .and_then(|p| p.file_name())
                    .and_then(|n| n.to_str())
                    .unwrap()
                    .to_string()
            })
            .collect();

        // Exactly one match: the session.json inside sess_02f1c107.
        assert_eq!(files.len(), 1);
        assert_eq!(names, vec!["sess_02f1c107"]);
    }

    #[test]
    fn test_scan_directory_nonexistent() {
        let files = scan_directory("/nonexistent/path/that/does/not/exist", "*.json");
        assert!(files.is_empty());
    }

    #[test]
    fn test_scan_all_clients_discovers_zcode_v2_sqlite() {
        let dir = TempDir::new().unwrap();
        let db_dir = dir.path().join(".zcode/cli/db");
        fs::create_dir_all(&db_dir).unwrap();
        let db_path = db_dir.join("db.sqlite");
        File::create(&db_path).unwrap();

        let result = scan_all_clients_with_env_strategy(
            dir.path().to_str().unwrap(),
            &["zcode".to_string()],
            false,
        );

        assert_eq!(result.zcode_db.as_deref(), Some(db_path.as_path()));
    }

    #[test]
    fn test_scan_all_clients_discovers_codebuddy_extension_logs() {
        let dir = TempDir::new().unwrap();
        let ide_dir = dir
            .path()
            .join("AppData")
            .join("Local")
            .join("CodeBuddyExtension")
            .join("Logs")
            .join("CodeBuddyIDE")
            .join("2026-07-01");
        let vscode_dir = dir
            .path()
            .join("AppData")
            .join("Local")
            .join("CodeBuddyExtension")
            .join("Logs")
            .join("VSCode")
            .join("2026-07-01");
        fs::create_dir_all(&ide_dir).unwrap();
        fs::create_dir_all(&vscode_dir).unwrap();
        let ide_log = ide_dir.join("ide.log");
        let vscode_log = vscode_dir.join("vscode.log");
        File::create(&ide_log).unwrap();
        File::create(&vscode_log).unwrap();

        let result = scan_all_clients_with_env_strategy(
            dir.path().to_str().unwrap(),
            &["codebuddy".to_string()],
            false,
        );

        let files = result.get(ClientId::CodeBuddy);
        assert_eq!(files.len(), 2);
        assert!(files.contains(&ide_log));
        assert!(files.contains(&vscode_log));
    }

    #[test]
    fn test_scan_all_clients_discovers_workbuddy_project_jsonl() {
        let dir = TempDir::new().unwrap();
        let project_dir = dir.path().join(".workbuddy/projects/project-a");
        fs::create_dir_all(&project_dir).unwrap();
        let session = project_dir.join("session.jsonl");
        File::create(&session).unwrap();

        let result = scan_all_clients_with_env_strategy(
            dir.path().to_str().unwrap(),
            &["workbuddy".to_string()],
            false,
        );

        let files = result.get(ClientId::WorkBuddy);
        assert_eq!(files.as_slice(), std::slice::from_ref(&session));
    }

    #[test]
    fn test_scan_all_clients_discovers_workbuddy_ai_project_jsonl() {
        let dir = TempDir::new().unwrap();
        // WorkBuddy 5.5 ("WorkBuddy AI") keeps sessions and `workbuddy.db`
        // under `~/.workbuddy-ai` (#1334); the legacy `~/.workbuddy` tree is
        // still scanned, so both trees contribute on upgraded installs.
        let new_project_dir = dir.path().join(".workbuddy-ai/projects/project-a");
        fs::create_dir_all(&new_project_dir).unwrap();
        let session = new_project_dir.join("session.jsonl");
        File::create(&session).unwrap();
        File::create(dir.path().join(".workbuddy-ai/workbuddy.db")).unwrap();

        let legacy_project_dir = dir.path().join(".workbuddy/projects/project-b");
        fs::create_dir_all(&legacy_project_dir).unwrap();
        let legacy_session = legacy_project_dir.join("older.jsonl");
        File::create(&legacy_session).unwrap();

        let result = scan_all_clients_with_env_strategy(
            dir.path().to_str().unwrap(),
            &["workbuddy".to_string()],
            false,
        );

        let files = result.get(ClientId::WorkBuddy);
        assert_eq!(files.len(), 3);
        assert!(files.contains(&session));
        assert!(files.contains(&legacy_session));
        assert!(files.contains(&dir.path().join(".workbuddy-ai/workbuddy.db")));
    }

    #[test]
    fn test_scan_directory_empty() {
        let dir = TempDir::new().unwrap();
        let files = scan_directory(dir.path().to_str().unwrap(), "*.json");
        assert!(files.is_empty());
    }

    #[test]
    fn test_scan_directory_deterministic_order() {
        let dir = TempDir::new().unwrap();
        let path = dir.path();

        for name in ["zebra.jsonl", "alpha.jsonl", "middle.jsonl", "beta.jsonl"] {
            File::create(path.join(name)).unwrap();
        }

        let first = scan_directory(path.to_str().unwrap(), "*.jsonl");
        let second = scan_directory(path.to_str().unwrap(), "*.jsonl");
        let third = scan_directory(path.to_str().unwrap(), "*.jsonl");

        assert_eq!(first, second, "Repeated scans must return identical order");
        assert_eq!(second, third, "Repeated scans must return identical order");

        let names: Vec<_> = first
            .iter()
            .map(|p| p.file_name().unwrap().to_str().unwrap())
            .collect();
        assert_eq!(
            names,
            vec!["alpha.jsonl", "beta.jsonl", "middle.jsonl", "zebra.jsonl"],
            "Results must be lexically sorted"
        );
    }

    fn setup_mock_opencode_dir(base: &std::path::Path) {
        let opencode_path = base.join(".local/share/opencode/storage/message/proj1");
        fs::create_dir_all(&opencode_path).unwrap();
        let mut file = File::create(opencode_path.join("msg_001.json")).unwrap();
        file.write_all(b"{}").unwrap();
    }

    fn setup_mock_claude_dir(base: &std::path::Path) {
        let claude_path = base.join(".claude/projects/myproject");
        fs::create_dir_all(&claude_path).unwrap();
        let mut file = File::create(claude_path.join("conversation.jsonl")).unwrap();
        file.write_all(b"").unwrap();
    }

    fn setup_mock_claude_transcripts_dir(base: &std::path::Path) -> PathBuf {
        let transcript_path = base.join(".claude/transcripts");
        fs::create_dir_all(&transcript_path).unwrap();
        let file_path = transcript_path.join("ses_123456789012345678901234567.jsonl");
        let mut file = File::create(&file_path).unwrap();
        file.write_all(b"").unwrap();
        file_path
    }

    fn setup_mock_codex_dir(base: &std::path::Path) {
        let codex_path = base.join(".codex/sessions");
        fs::create_dir_all(&codex_path).unwrap();
        let mut file = File::create(codex_path.join("session.jsonl")).unwrap();
        file.write_all(b"").unwrap();
    }

    fn setup_mock_codex_archived_dir(base: &std::path::Path) {
        let archived_path = base.join(".codex/archived_sessions");
        fs::create_dir_all(&archived_path).unwrap();
        let mut file = File::create(archived_path.join("archived.jsonl")).unwrap();
        file.write_all(b"").unwrap();
    }

    fn setup_mock_gemini_dir(base: &std::path::Path) {
        let gemini_path = base.join(".gemini/tmp/123/chats");
        fs::create_dir_all(&gemini_path).unwrap();
        let mut file = File::create(gemini_path.join("session-abc.json")).unwrap();
        file.write_all(b"{}").unwrap();
    }

    fn setup_mock_pi_dir(base: &std::path::Path) {
        let pi_path = base.join(".pi/agent/sessions/--test--");
        fs::create_dir_all(&pi_path).unwrap();
        let mut file = File::create(pi_path.join("1733011200000_pi_ses_001.jsonl")).unwrap();
        file.write_all(b"{}").unwrap();
    }

    fn setup_mock_kimchi_dir(base: &std::path::Path) {
        let kimchi_path = base.join(".config/kimchi/harness/sessions/--test--");
        fs::create_dir_all(&kimchi_path).unwrap();
        let mut file =
            File::create(kimchi_path.join("2026-08-01T00-00-00Z_kimchi_ses_001.jsonl")).unwrap();
        file.write_all(b"{}").unwrap();
    }

    fn setup_mock_kiro_dir(base: &std::path::Path) {
        let kiro_path = base.join(".kiro/sessions/cli");
        fs::create_dir_all(&kiro_path).unwrap();
        File::create(kiro_path.join("session-001.json")).unwrap();
    }

    fn setup_mock_kiro_global_storage_dir(base: &std::path::Path) {
        let root = base.join("Library/Application Support/Kiro/User/globalStorage/kiro.kiroagent");
        let workspace = root.join("workspace-a");
        fs::create_dir_all(&workspace).unwrap();
        File::create(workspace.join("execution.chat")).unwrap();
        File::create(workspace.join("session.json")).unwrap();
        File::create(workspace.join("execution")).unwrap();
    }

    fn setup_mock_senpi_dir(base: &std::path::Path) {
        let senpi_path = base.join(".senpi/agent/sessions/--Users-someone-project--");
        fs::create_dir_all(&senpi_path).unwrap();
        let mut file = File::create(
            senpi_path.join("2026-07-29T15-19-53-436Z_019fae75-f35c-7b20-8d6f-e6dea8f7d9f5.jsonl"),
        )
        .unwrap();
        file.write_all(b"{}").unwrap();
    }

    fn setup_mock_omp_dir(base: &std::path::Path) {
        let omp_path = base.join(".omp/agent/sessions/--omp-test--");
        fs::create_dir_all(&omp_path).unwrap();
        let mut file =
            File::create(omp_path.join("2026-04-06T03-04-28Z_omp_ses_001.jsonl")).unwrap();
        file.write_all(b"{}").unwrap();
    }

    fn setup_mock_zed_xdg_db(base: &std::path::Path) -> PathBuf {
        let zed_db = base.join(".local/share/zed/threads/threads.db");
        fs::create_dir_all(zed_db.parent().unwrap()).unwrap();
        File::create(&zed_db).unwrap();
        zed_db
    }

    #[cfg(target_os = "macos")]
    fn setup_mock_zed_macos_db(base: &std::path::Path) -> PathBuf {
        let zed_db = base.join("Library/Application Support/Zed/threads/threads.db");
        fs::create_dir_all(zed_db.parent().unwrap()).unwrap();
        File::create(&zed_db).unwrap();
        zed_db
    }

    fn setup_mock_kimi_dir(base: &std::path::Path) {
        let kimi_session = base.join(".kimi/sessions/group1/session-uuid-1");
        fs::create_dir_all(&kimi_session).unwrap();
        let mut file = File::create(kimi_session.join("wire.jsonl")).unwrap();
        file.write_all(b"{\"type\": \"metadata\", \"protocol_version\": \"1.3\"}\n")
            .unwrap();
    }

    /// Kimi Code lays sessions out as
    /// `<root>/sessions/WORKSPACE/SESSION/agents/AGENT/wire.jsonl`, where
    /// `<root>` is `~/.kimi-code` or whatever KIMI_CODE_HOME points at.
    fn setup_mock_kimi_code_dir(root: &std::path::Path) -> PathBuf {
        let agent_dir = root.join("sessions/workspace-1/session-uuid-1/agents/main");
        fs::create_dir_all(&agent_dir).unwrap();
        let wire = agent_dir.join("wire.jsonl");
        let mut file = File::create(&wire).unwrap();
        file.write_all(b"{\"type\": \"metadata\", \"protocol_version\": \"1.3\"}\n")
            .unwrap();
        wire
    }

    fn setup_mock_grok_dir(base: &std::path::Path) {
        let grok_session = base.join(".grok/sessions/%2Ftmp%2Fproject/session-uuid-1");
        fs::create_dir_all(&grok_session).unwrap();
        let mut file = File::create(grok_session.join("updates.jsonl")).unwrap();
        file.write_all(b"{\"method\":\"session/update\"}\n")
            .unwrap();
    }

    #[test]
    #[serial]
    fn test_grok_extra_scan_path_discovers_both_sources() {
        // Regression guard: `scanner.extraScanPaths.grok` roots must receive
        // the same dual-source discovery as the primary Grok home — legacy
        // `updates.jsonl` under the configured root AND the sibling
        // `logs/unified.jsonl` derived from the Grok home. Previously the
        // unified log was only added for the resolved primary home, so an
        // alternate root contributed only the registered `updates.jsonl`
        // pattern and its inference breakdowns were silently missed.
        let mut env = EnvGuard::capture(&["GROK_HOME", "TOKSCALE_EXTRA_DIRS"]);
        env.remove("GROK_HOME");
        env.remove("TOKSCALE_EXTRA_DIRS");

        let home = TempDir::new().unwrap();
        let alt_home = TempDir::new().unwrap();

        // Alternate Grok home laid out like a real ~/.grok.
        let alt_session = alt_home
            .path()
            .join("sessions/%2Ftmp%2Fproject/session-alt");
        fs::create_dir_all(&alt_session).unwrap();
        File::create(alt_session.join("updates.jsonl")).unwrap();
        // A nested legacy update NOT under sessions/ — the configured root is
        // a recursive scan root, so nested updates.jsonl must keep matching
        // instead of being replaced by a sessions/ subdirectory task.
        let nested = alt_home.path().join("imports/nested");
        fs::create_dir_all(&nested).unwrap();
        File::create(nested.join("updates.jsonl")).unwrap();
        fs::create_dir_all(alt_home.path().join("logs")).unwrap();
        File::create(alt_home.path().join("logs/unified.jsonl")).unwrap();

        let settings: ScannerSettings = serde_json::from_value(serde_json::json!({
            "extraScanPaths": {
                "grok": [alt_home.path()]
            }
        }))
        .unwrap();

        let result = scan_all_clients_with_scanner_settings(
            home.path().to_str().unwrap(),
            &["grok".to_string()],
            true,
            &settings,
        );

        let files = result.get(ClientId::Grok);
        assert_eq!(
            files
                .iter()
                .filter(|p| p.ends_with("updates.jsonl"))
                .count(),
            2,
            "alternate Grok root must keep recursive updates.jsonl discovery: {files:?}"
        );
        assert!(
            files.iter().any(|p| p.ends_with("unified.jsonl")),
            "alternate Grok root must contribute logs/unified.jsonl: {files:?}"
        );
    }

    #[test]
    #[serial]
    fn test_grok_extra_scan_path_sessions_shape_discovers_unified_log() {
        // extraScanPaths.grok may point at the `sessions` subdirectory (the
        // shape the primary resolution returns) instead of the home itself;
        // the unified log is derived from the parent home either way.
        let mut env = EnvGuard::capture(&["GROK_HOME", "TOKSCALE_EXTRA_DIRS"]);
        env.remove("GROK_HOME");
        env.remove("TOKSCALE_EXTRA_DIRS");

        let home = TempDir::new().unwrap();
        let alt_home = TempDir::new().unwrap();

        let alt_session = alt_home
            .path()
            .join("sessions/%2Ftmp%2Fproject/session-alt");
        fs::create_dir_all(&alt_session).unwrap();
        File::create(alt_session.join("updates.jsonl")).unwrap();
        fs::create_dir_all(alt_home.path().join("logs")).unwrap();
        File::create(alt_home.path().join("logs/unified.jsonl")).unwrap();

        let settings: ScannerSettings = serde_json::from_value(serde_json::json!({
            "extraScanPaths": {
                "grok": [alt_home.path().join("sessions")]
            }
        }))
        .unwrap();

        let result = scan_all_clients_with_scanner_settings(
            home.path().to_str().unwrap(),
            &["grok".to_string()],
            true,
            &settings,
        );

        let files = result.get(ClientId::Grok);
        assert_eq!(
            files.len(),
            2,
            "expected updates.jsonl + unified.jsonl: {files:?}"
        );
        assert!(files.iter().any(|p| p.ends_with("updates.jsonl")));
        assert!(files.iter().any(|p| p.ends_with("unified.jsonl")));
    }

    #[test]
    #[serial]
    fn test_grok_extra_scan_path_nested_session_shape_discovers_unified_log() {
        // A root below a mixed-case `sessions` directory still belongs to the
        // surrounding Grok home, so its sibling logs/unified.jsonl is found.
        let mut env = EnvGuard::capture(&["GROK_HOME", "TOKSCALE_EXTRA_DIRS"]);
        env.remove("GROK_HOME");
        env.remove("TOKSCALE_EXTRA_DIRS");

        let home = TempDir::new().unwrap();
        let alt_home = TempDir::new().unwrap();

        let alt_session = alt_home
            .path()
            .join("Sessions/%2Ftmp%2Fproject/session-alt");
        fs::create_dir_all(&alt_session).unwrap();
        File::create(alt_session.join("updates.jsonl")).unwrap();
        fs::create_dir_all(alt_home.path().join("logs")).unwrap();
        File::create(alt_home.path().join("logs/unified.jsonl")).unwrap();

        let settings: ScannerSettings = serde_json::from_value(serde_json::json!({
            "extraScanPaths": {
                "grok": [alt_session]
            }
        }))
        .unwrap();

        let result = scan_all_clients_with_scanner_settings(
            home.path().to_str().unwrap(),
            &["grok".to_string()],
            true,
            &settings,
        );

        let files = result.get(ClientId::Grok);
        assert_eq!(
            files.len(),
            2,
            "expected updates.jsonl + unified.jsonl: {files:?}"
        );
        assert!(files.iter().any(|p| p.ends_with("updates.jsonl")));
        assert!(files.iter().any(|p| p.ends_with("unified.jsonl")));
    }

    #[test]
    #[serial]
    fn test_grok_extra_roots_scan_agent_host_sessions_exactly_where_clients_reports_them() {
        let mut env = EnvGuard::capture(&["GROK_HOME", "TOKSCALE_EXTRA_DIRS"]);
        env.remove("GROK_HOME");
        env.remove("TOKSCALE_EXTRA_DIRS");
        let empty_home = TempDir::new().unwrap();
        let scan = |root: &Path| {
            let settings: ScannerSettings =
                serde_json::from_value(serde_json::json!({"extraScanPaths": {"grok": [root]}}))
                    .unwrap();
            scan_all_clients_with_scanner_settings(
                empty_home.path().to_str().unwrap(),
                &["grok".to_string()],
                false,
                &settings,
            )
            .get(ClientId::Grok)
            .to_vec()
        };

        // A root spelled `Agent-Host` names the home's `agent-host` directory, even where
        // that spelling does not exist on a case-sensitive filesystem.
        let alt = TempDir::new().unwrap();
        fs::create_dir_all(alt.path().join("agent-host/sessions/s1")).unwrap();
        File::create(alt.path().join("agent-host/sessions/s1/usage.json")).unwrap();
        let case_variant = alt.path().join("Agent-Host");
        let home = grok_home_from_scan_root(&case_variant);
        assert!(grok_extra_root_scans_agent_host_sessions(
            &case_variant,
            &home
        ));
        let found = scan(&case_variant);
        assert_eq!(
            found.iter().filter(|p| p.ends_with("usage.json")).count(),
            1,
            "{found:?}"
        );

        // A Grok home whose `agent-host` directory is a symlink (moved to another disk).
        #[cfg(unix)]
        {
            let linked_home = TempDir::new().unwrap();
            let real = TempDir::new().unwrap();
            fs::create_dir_all(real.path().join("sessions/s2")).unwrap();
            File::create(real.path().join("sessions/s2/usage.json")).unwrap();
            std::os::unix::fs::symlink(real.path(), linked_home.path().join("agent-host")).unwrap();
            fs::create_dir_all(linked_home.path().join("logs")).unwrap();
            File::create(linked_home.path().join("logs/unified.jsonl")).unwrap();
            let home = grok_home_from_scan_root(linked_home.path());
            assert!(grok_extra_root_scans_agent_host_sessions(
                linked_home.path(),
                &home
            ));
            let found = scan(linked_home.path());
            assert_eq!(
                found.iter().filter(|p| p.ends_with("usage.json")).count(),
                1,
                "{found:?}"
            );
            assert!(found.iter().any(|p| p.ends_with("unified.jsonl")));
        }
    }

    #[test]
    fn test_scan_root_dedup_walks_a_non_grok_root_once_across_patterns() {
        let root = TempDir::new().unwrap();
        let mut tasks = Vec::new();
        let mut seen = HashSet::new();
        for pattern in ["*.jsonl", "*.json"] {
            push_unique_scan_task_with_pattern(
                &mut tasks,
                &mut seen,
                ClientId::Codex,
                root.path(),
                pattern,
            );
        }
        assert_eq!(tasks.len(), 1, "other clients still walk a root once");
    }

    #[test]
    #[serial]
    fn test_grok_default_and_extra_scan_paths_discover_agent_host_usage() {
        let mut env = EnvGuard::capture(&["GROK_HOME", "TOKSCALE_EXTRA_DIRS"]);
        env.remove("GROK_HOME");
        env.remove("TOKSCALE_EXTRA_DIRS");

        // Default home discovers agent-host usage.json even when ~/.grok/sessions is absent.
        let home = TempDir::new().unwrap();
        fs::create_dir_all(home.path().join(".grok/agent-host/sessions/sess-default")).unwrap();
        File::create(
            home.path()
                .join(".grok/agent-host/sessions/sess-default/usage.json"),
        )
        .unwrap();
        fs::create_dir_all(home.path().join(".grok/logs")).unwrap();
        File::create(home.path().join(".grok/logs/unified.jsonl")).unwrap();

        let default_files = scan_all_clients_with_scanner_settings(
            home.path().to_str().unwrap(),
            &["grok".to_string()],
            true,
            &ScannerSettings::default(),
        );
        let default_grok = default_files.get(ClientId::Grok);
        assert_eq!(default_grok.len(), 2, "{default_grok:?}");
        assert!(default_grok.iter().any(|p| p.ends_with("usage.json")));
        assert!(default_grok.iter().any(|p| p.ends_with("unified.jsonl")));

        // extraScanPaths pointing at a single agent-host session discovers its usage.json and
        // sibling logs/unified.jsonl without pulling in other sessions; pointing at alt_home
        // discovers all sessions.
        let alt_home = TempDir::new().unwrap();
        let target = alt_home.path().join("agent-host/sessions/sess-target");
        let sibling = alt_home.path().join("agent-host/sessions/sess-sibling");
        fs::create_dir_all(&target).unwrap();
        fs::create_dir_all(&sibling).unwrap();
        File::create(target.join("usage.json")).unwrap();
        File::create(sibling.join("usage.json")).unwrap();
        fs::create_dir_all(alt_home.path().join("logs")).unwrap();
        File::create(alt_home.path().join("logs/unified.jsonl")).unwrap();

        let empty_home = TempDir::new().unwrap();
        let scoped: ScannerSettings =
            serde_json::from_value(serde_json::json!({"extraScanPaths": {"grok": [target]}}))
                .unwrap();
        let scoped_result = scan_all_clients_with_scanner_settings(
            empty_home.path().to_str().unwrap(),
            &["grok".to_string()],
            true,
            &scoped,
        );
        let scoped_grok = scoped_result.get(ClientId::Grok);
        assert_eq!(scoped_grok.len(), 2, "{scoped_grok:?}");
        assert!(scoped_grok
            .iter()
            .any(|p| p.ends_with("sess-target/usage.json")));
        assert!(scoped_grok.iter().any(|p| p.ends_with("unified.jsonl")));

        let full: ScannerSettings = serde_json::from_value(
            serde_json::json!({"extraScanPaths": {"grok": [alt_home.path()]}}),
        )
        .unwrap();
        let full_result = scan_all_clients_with_scanner_settings(
            empty_home.path().to_str().unwrap(),
            &["grok".to_string()],
            true,
            &full,
        );
        let full_grok = full_result.get(ClientId::Grok);
        assert_eq!(
            full_grok
                .iter()
                .filter(|p| p.ends_with("usage.json"))
                .count(),
            2,
            "{full_grok:?}"
        );
        assert!(full_grok.iter().any(|p| p.ends_with("unified.jsonl")));

        // Custom GROK_HOME whose basename is literally `agent-host` must still
        // resolve its own agent-host/sessions and logs/unified.jsonl.
        let custom_parent = TempDir::new().unwrap();
        let custom_home = custom_parent.path().join("agent-host");
        fs::create_dir_all(custom_home.join("agent-host/sessions/sess-custom")).unwrap();
        File::create(custom_home.join("agent-host/sessions/sess-custom/usage.json")).unwrap();
        fs::create_dir_all(custom_home.join("logs")).unwrap();
        File::create(custom_home.join("logs/unified.jsonl")).unwrap();
        env.set("GROK_HOME", custom_home.to_str().unwrap());

        let custom_result = scan_all_clients_with_scanner_settings(
            empty_home.path().to_str().unwrap(),
            &["grok".to_string()],
            true,
            &ScannerSettings::default(),
        );
        let custom_grok = custom_result.get(ClientId::Grok);
        assert_eq!(custom_grok.len(), 2, "{custom_grok:?}");
        assert!(custom_grok
            .iter()
            .any(|p| p.ends_with("sess-custom/usage.json")));
        assert!(custom_grok.iter().any(|p| p.ends_with("unified.jsonl")));
        env.remove("GROK_HOME");

        // extraScanPaths pointing at `<alt_home>/sessions` discovers sibling
        // `agent-host/sessions/**/usage.json` and `logs/unified.jsonl`.
        let alt_sessions = alt_home.path().join("sessions");
        fs::create_dir_all(&alt_sessions).unwrap();
        let via_sessions: ScannerSettings =
            serde_json::from_value(serde_json::json!({"extraScanPaths": {"grok": [alt_sessions]}}))
                .unwrap();
        let via_sessions_grok = scan_all_clients_with_scanner_settings(
            empty_home.path().to_str().unwrap(),
            &["grok".to_string()],
            true,
            &via_sessions,
        );
        let via_sessions_files = via_sessions_grok.get(ClientId::Grok);
        assert_eq!(
            via_sessions_files
                .iter()
                .filter(|p| p.ends_with("usage.json"))
                .count(),
            2,
            "{via_sessions_files:?}"
        );
        assert!(via_sessions_files
            .iter()
            .any(|p| p.ends_with("unified.jsonl")));

        // extraScanPaths pointing at `<alt_home>/agent-host` discovers usage.json
        // and sibling `logs/unified.jsonl`, even when an unrelated ancestor dir
        // is named `sessions` (must not climb past `agent-host`).
        let nested_parent = TempDir::new().unwrap();
        let nested_home = nested_parent.path().join("sessions/laptop/.grok");
        fs::create_dir_all(nested_home.join("agent-host/sessions/s1")).unwrap();
        File::create(nested_home.join("agent-host/sessions/s1/usage.json")).unwrap();
        fs::create_dir_all(nested_home.join("logs")).unwrap();
        File::create(nested_home.join("logs/unified.jsonl")).unwrap();

        for root in [nested_home.join("agent-host"), nested_home.clone()] {
            let settings: ScannerSettings =
                serde_json::from_value(serde_json::json!({"extraScanPaths": {"grok": [root]}}))
                    .unwrap();
            let result = scan_all_clients_with_scanner_settings(
                empty_home.path().to_str().unwrap(),
                &["grok".to_string()],
                true,
                &settings,
            );
            let grok_files = result.get(ClientId::Grok);
            assert_eq!(grok_files.len(), 2, "{grok_files:?}");
            assert!(grok_files.iter().any(|p| p.ends_with("s1/usage.json")));
            assert!(grok_files.iter().any(|p| p.ends_with("unified.jsonl")));
        }

        // Listing `logs/unified.jsonl` before `<alt_home>` must not let the
        // `updates.jsonl|usage.json` task shadow the `unified.jsonl` task on
        // the same canonical path.
        let unified_first: ScannerSettings = serde_json::from_value(serde_json::json!({
            "extraScanPaths": {
                "grok": [alt_home.path().join("logs/unified.jsonl"), alt_home.path()]
            }
        }))
        .unwrap();
        let unified_first_result = scan_all_clients_with_scanner_settings(
            empty_home.path().to_str().unwrap(),
            &["grok".to_string()],
            true,
            &unified_first,
        );
        let unified_first_grok = unified_first_result.get(ClientId::Grok);
        assert!(
            unified_first_grok
                .iter()
                .any(|p| p.ends_with("unified.jsonl")),
            "{unified_first_grok:?}"
        );
    }

    #[test]
    #[serial]
    fn test_grok_scanner_skips_legacy_usage_json_across_primary_and_extra_roots() {
        let mut env = EnvGuard::capture(&["GROK_HOME", "TOKSCALE_EXTRA_DIRS"]);
        env.remove("GROK_HOME");
        env.remove("TOKSCALE_EXTRA_DIRS");

        // Primary home with legacy paired `{updates.jsonl, usage.json}`, a legacy
        // `usage.json`-only dir under `sessions/`, and a real `agent-host/sessions`
        // `usage.json`.
        let home = TempDir::new().unwrap();
        let legacy_paired = home.path().join(".grok/sessions/%2Ftmp%2Fproj/sess-paired");
        let legacy_only_usage = home
            .path()
            .join(".grok/sessions/%2Ftmp%2Fproj/sess-only-usage");
        let ah_session = home.path().join(".grok/agent-host/sessions/sess-ah");
        fs::create_dir_all(&legacy_paired).unwrap();
        fs::create_dir_all(&legacy_only_usage).unwrap();
        fs::create_dir_all(&ah_session).unwrap();
        File::create(legacy_paired.join("updates.jsonl")).unwrap();
        File::create(legacy_paired.join("usage.json")).unwrap();
        File::create(legacy_only_usage.join("usage.json")).unwrap();
        File::create(ah_session.join("usage.json")).unwrap();

        let primary = scan_all_clients_with_scanner_settings(
            home.path().to_str().unwrap(),
            &["grok".to_string()],
            true,
            &ScannerSettings::default(),
        );
        let primary_files = primary.get(ClientId::Grok);
        assert_eq!(primary_files.len(), 2, "{primary_files:?}");
        assert!(primary_files
            .iter()
            .any(|p| p.ends_with("sess-paired/updates.jsonl")));
        assert!(primary_files
            .iter()
            .any(|p| p.ends_with("sess-ah/usage.json")));
        assert!(!primary_files
            .iter()
            .any(|p| p.ends_with("sess-paired/usage.json")));
        assert!(!primary_files
            .iter()
            .any(|p| p.ends_with("sess-only-usage/usage.json")));

        // Alternate Grok home containing both legacy paired sessions and agent-host.
        let empty_home = TempDir::new().unwrap();
        let alt_home = TempDir::new().unwrap();
        let alt_legacy = alt_home
            .path()
            .join("sessions/%2Ftmp%2Falt/sess-alt-legacy");
        let alt_ah = alt_home.path().join("agent-host/sessions/sess-alt-ah");
        fs::create_dir_all(&alt_legacy).unwrap();
        fs::create_dir_all(&alt_ah).unwrap();
        File::create(alt_legacy.join("updates.jsonl")).unwrap();
        File::create(alt_legacy.join("usage.json")).unwrap();
        File::create(alt_ah.join("usage.json")).unwrap();

        let scan_extra = |root: &Path| {
            let settings: ScannerSettings =
                serde_json::from_value(serde_json::json!({"extraScanPaths": {"grok": [root]}}))
                    .unwrap();
            scan_all_clients_with_scanner_settings(
                empty_home.path().to_str().unwrap(),
                &["grok".to_string()],
                false,
                &settings,
            )
            .get(ClientId::Grok)
            .to_vec()
        };

        // (a) `<alt_home>` skips legacy `usage.json` and keeps legacy `updates.jsonl`
        // plus `agent-host/sessions/**/usage.json`.
        let from_alt_home = scan_extra(alt_home.path());
        assert_eq!(from_alt_home.len(), 2, "{from_alt_home:?}");
        assert!(from_alt_home
            .iter()
            .any(|p| p.ends_with("sess-alt-legacy/updates.jsonl")));
        assert!(from_alt_home
            .iter()
            .any(|p| p.ends_with("sess-alt-ah/usage.json")));
        assert!(!from_alt_home
            .iter()
            .any(|p| p.ends_with("sess-alt-legacy/usage.json")));

        // (b) `<sessions_home>/sessions` and real uppercase `<case_home>/Sessions`
        // skip even a `usage.json`-only legacy directory while still discovering
        // sibling `agent-host/sessions/**/usage.json`.
        let sessions_home = TempDir::new().unwrap();
        let sessions_only_usage = sessions_home
            .path()
            .join("sessions/%2Ftmp%2Falt/sess-only-usage");
        let sessions_ah = sessions_home.path().join("agent-host/sessions/sess-ah");
        fs::create_dir_all(&sessions_only_usage).unwrap();
        fs::create_dir_all(&sessions_ah).unwrap();
        File::create(sessions_only_usage.join("usage.json")).unwrap();
        File::create(sessions_ah.join("usage.json")).unwrap();

        let from_sessions_only = scan_extra(&sessions_home.path().join("sessions"));
        assert_eq!(from_sessions_only.len(), 1, "{from_sessions_only:?}");
        assert!(from_sessions_only
            .iter()
            .any(|p| p.ends_with("sess-ah/usage.json")));
        assert!(!from_sessions_only
            .iter()
            .any(|p| p.ends_with("sess-only-usage/usage.json")));

        let case_home = TempDir::new().unwrap();
        let case_only_usage = case_home
            .path()
            .join("Sessions/%2Ftmp%2Falt/sess-only-usage");
        let case_ah = case_home.path().join("agent-host/sessions/sess-ah");
        fs::create_dir_all(&case_only_usage).unwrap();
        fs::create_dir_all(&case_ah).unwrap();
        File::create(case_only_usage.join("usage.json")).unwrap();
        File::create(case_ah.join("usage.json")).unwrap();

        let from_case_sessions = scan_extra(&case_home.path().join("Sessions"));
        assert_eq!(from_case_sessions.len(), 1, "{from_case_sessions:?}");
        assert!(from_case_sessions
            .iter()
            .any(|p| p.ends_with("sess-ah/usage.json")));
        assert!(!from_case_sessions
            .iter()
            .any(|p| p.ends_with("sess-only-usage/usage.json")));

        let from_alt_sessions = scan_extra(&alt_home.path().join("sessions"));
        assert_eq!(from_alt_sessions.len(), 2, "{from_alt_sessions:?}");
        assert!(from_alt_sessions
            .iter()
            .any(|p| p.ends_with("sess-alt-legacy/updates.jsonl")));
        assert!(from_alt_sessions
            .iter()
            .any(|p| p.ends_with("sess-alt-ah/usage.json")));
        assert!(!from_alt_sessions
            .iter()
            .any(|p| p.ends_with("sess-alt-legacy/usage.json")));

        // (c) Direct `<alt_home>/agent-host` and `<alt_home>/agent-host/sessions`
        // are not classified as legacy sessions roots and still discover `usage.json`.
        let from_direct_ah = scan_extra(&alt_home.path().join("agent-host"));
        assert_eq!(from_direct_ah.len(), 1, "{from_direct_ah:?}");
        assert!(from_direct_ah
            .iter()
            .any(|p| p.ends_with("sess-alt-ah/usage.json")));

        let from_direct_ah_sessions = scan_extra(&alt_home.path().join("agent-host/sessions"));
        assert_eq!(
            from_direct_ah_sessions.len(),
            1,
            "{from_direct_ah_sessions:?}"
        );
        assert!(from_direct_ah_sessions
            .iter()
            .any(|p| p.ends_with("sess-alt-ah/usage.json")));

        // (d) Scoped legacy session directories and direct legacy `usage.json` files
        // skip both paired and `usage.json`-only legacy directories, and `<home>`
        // itself also skips `usage.json`-only legacy directories under `sessions/`
        // and `Sessions/`.
        let from_scoped = scan_extra(&alt_legacy);
        assert_eq!(from_scoped.len(), 1, "{from_scoped:?}");
        assert!(from_scoped
            .iter()
            .any(|p| p.ends_with("sess-alt-legacy/updates.jsonl")));

        let from_direct_legacy_usage = scan_extra(&alt_legacy.join("usage.json"));
        assert!(
            from_direct_legacy_usage.is_empty(),
            "{from_direct_legacy_usage:?}"
        );

        let from_sessions_home = scan_extra(sessions_home.path());
        assert_eq!(from_sessions_home.len(), 1, "{from_sessions_home:?}");
        assert!(from_sessions_home
            .iter()
            .any(|p| p.ends_with("sess-ah/usage.json")));
        assert!(!from_sessions_home
            .iter()
            .any(|p| p.ends_with("sess-only-usage/usage.json")));

        let from_case_home = scan_extra(case_home.path());
        assert_eq!(from_case_home.len(), 1, "{from_case_home:?}");

        // (e) Multi-home archive root skips nested `<machine>/.grok/sessions/**/usage.json`
        // while keeping `<machine>/.grok/agent-host/sessions/**/usage.json`.
        let archive_root = TempDir::new().unwrap();
        let archive_legacy = archive_root
            .path()
            .join("mac/.grok/sessions/%2Ftmp%2Fproj/sess-legacy-only");
        let archive_ah = archive_root
            .path()
            .join("mac/.grok/agent-host/sessions/sess-ah");
        fs::create_dir_all(&archive_legacy).unwrap();
        fs::create_dir_all(&archive_ah).unwrap();
        File::create(archive_legacy.join("usage.json")).unwrap();
        File::create(archive_ah.join("usage.json")).unwrap();
        let from_archive = scan_extra(archive_root.path());
        assert_eq!(from_archive.len(), 1, "{from_archive:?}");
        assert!(from_archive
            .iter()
            .any(|p| p.ends_with("sess-ah/usage.json")));
        assert!(!from_archive
            .iter()
            .any(|p| p.ends_with("sess-legacy-only/usage.json")));
        assert!(from_case_home
            .iter()
            .any(|p| p.ends_with("sess-ah/usage.json")));
        assert!(!from_case_home
            .iter()
            .any(|p| p.ends_with("sess-only-usage/usage.json")));

        assert!(
            scan_extra(&sessions_only_usage).is_empty(),
            "nested usage.json-only dir under <home>/sessions must be skipped"
        );
        assert!(
            scan_extra(&sessions_only_usage.join("usage.json")).is_empty(),
            "direct usage.json under <home>/sessions must be skipped"
        );
        assert!(
            scan_extra(&case_only_usage).is_empty(),
            "nested usage.json-only dir under <home>/Sessions must be skipped"
        );

        // (e) Custom Grok home literally named `sessions`: via both `GROK_HOME` and
        // `extraScanPaths`, legacy `sessions/**/usage.json` (paired or `usage.json`-only)
        // is skipped while `updates.jsonl` and `agent-host/sessions/**/usage.json` are kept.
        let custom_parent = TempDir::new().unwrap();
        let custom_home = custom_parent.path().join("sessions");
        let custom_paired = custom_home.join("sessions/%2Ftmp%2Fproj/sess-paired");
        let custom_only_usage = custom_home.join("sessions/%2Ftmp%2Fproj/sess-only-usage");
        let custom_ah = custom_home.join("agent-host/sessions/sess-custom-ah");
        fs::create_dir_all(&custom_paired).unwrap();
        fs::create_dir_all(&custom_only_usage).unwrap();
        fs::create_dir_all(&custom_ah).unwrap();
        File::create(custom_paired.join("updates.jsonl")).unwrap();
        File::create(custom_paired.join("usage.json")).unwrap();
        File::create(custom_only_usage.join("usage.json")).unwrap();
        File::create(custom_ah.join("usage.json")).unwrap();

        env.set("GROK_HOME", custom_home.to_str().unwrap());
        let from_custom_env = scan_all_clients_with_scanner_settings(
            empty_home.path().to_str().unwrap(),
            &["grok".to_string()],
            true,
            &ScannerSettings::default(),
        );
        let from_custom_env_files = from_custom_env.get(ClientId::Grok);
        assert_eq!(from_custom_env_files.len(), 2, "{from_custom_env_files:?}");
        assert!(from_custom_env_files
            .iter()
            .any(|p| p.ends_with("sess-paired/updates.jsonl")));
        assert!(from_custom_env_files
            .iter()
            .any(|p| p.ends_with("sess-custom-ah/usage.json")));
        assert!(!from_custom_env_files
            .iter()
            .any(|p| p.ends_with("sess-paired/usage.json")));
        assert!(!from_custom_env_files
            .iter()
            .any(|p| p.ends_with("sess-only-usage/usage.json")));
        env.remove("GROK_HOME");

        let custom_extra_parent = TempDir::new().unwrap();
        let custom_extra_home = custom_extra_parent.path().join("sessions");
        let custom_extra_paired = custom_extra_home.join("sessions/%2Ftmp%2Fproj/sess-paired");
        let custom_extra_only_usage =
            custom_extra_home.join("sessions/%2Ftmp%2Fproj/sess-only-usage");
        let custom_extra_ah = custom_extra_home.join("agent-host/sessions/sess-custom-ah");
        fs::create_dir_all(&custom_extra_paired).unwrap();
        fs::create_dir_all(&custom_extra_only_usage).unwrap();
        fs::create_dir_all(&custom_extra_ah).unwrap();
        File::create(custom_extra_paired.join("updates.jsonl")).unwrap();
        File::create(custom_extra_paired.join("usage.json")).unwrap();
        File::create(custom_extra_only_usage.join("usage.json")).unwrap();
        File::create(custom_extra_ah.join("usage.json")).unwrap();

        let from_custom_extra = scan_extra(&custom_extra_home);
        assert_eq!(from_custom_extra.len(), 2, "{from_custom_extra:?}");
        assert!(from_custom_extra
            .iter()
            .any(|p| p.ends_with("sess-paired/updates.jsonl")));
        assert!(from_custom_extra
            .iter()
            .any(|p| p.ends_with("sess-custom-ah/usage.json")));
        assert!(!from_custom_extra
            .iter()
            .any(|p| p.ends_with("sess-paired/usage.json")));
        assert!(!from_custom_extra
            .iter()
            .any(|p| p.ends_with("sess-only-usage/usage.json")));

        // (f) Standalone exported `usage.json` directory without sibling `updates.jsonl`
        // is still discovered.
        let export_dir = TempDir::new().unwrap();
        File::create(export_dir.path().join("usage.json")).unwrap();
        let from_export = scan_extra(export_dir.path());
        assert_eq!(from_export.len(), 1, "{from_export:?}");
        assert!(from_export.iter().any(|p| p.ends_with("usage.json")));
    }

    fn setup_mock_jcode_dir(base: &std::path::Path) {
        let jcode_sessions = base.join(".jcode/sessions");
        fs::create_dir_all(&jcode_sessions).unwrap();
        File::create(jcode_sessions.join("session_fixture.json")).unwrap();
        File::create(jcode_sessions.join("not-a-session.json")).unwrap();
    }

    fn setup_mock_muse_dir(base: &std::path::Path) {
        // Mirror the real layout: ~/.local/share/muse/sessions/YYYY/MM/DD/<uuid>/
        // with a subagent transcript nested beside the parent session.
        let session_dir = base.join(".local/share/muse/sessions/2026/09/18/session-fixture");
        fs::create_dir_all(&session_dir).unwrap();
        File::create(session_dir.join("session.jsonl")).unwrap();
        let subagent_dir = session_dir.join("subagent/child-fixture");
        fs::create_dir_all(&subagent_dir).unwrap();
        File::create(subagent_dir.join("session.jsonl")).unwrap();
        File::create(session_dir.join("cli-fixture.log")).unwrap();
    }

    fn setup_mock_openclaw_dir(base: &std::path::Path) {
        // Mirror real OpenClaw layout: ~/.openclaw/agents/<agentId>/sessions/*.jsonl
        let openclaw_sessions = base.join(".openclaw/agents/main/sessions");
        fs::create_dir_all(&openclaw_sessions).unwrap();

        let mut transcript = File::create(openclaw_sessions.join("session-abc.jsonl")).unwrap();
        transcript.write_all(b"{}").unwrap();

        let mut archived_deleted =
            File::create(openclaw_sessions.join("session-deleted.jsonl.deleted.123")).unwrap();
        archived_deleted.write_all(b"{}").unwrap();

        let mut archived_reset =
            File::create(openclaw_sessions.join("session-reset.jsonl.reset.456")).unwrap();
        archived_reset.write_all(b"{}").unwrap();

        // Even if an index exists, we should count JSONL transcripts (not sessions.json only)
        let mut index = File::create(openclaw_sessions.join("sessions.json")).unwrap();
        index.write_all(b"{}").unwrap();
    }

    /// The other copies OpenClaw leaves beside a transcript: a doctor backup
    /// and a quarantined file (both transcript format), and the Codex
    /// plugin's binding sidecar (JSON metadata, not a transcript).
    fn setup_mock_openclaw_transcript_copies(base: &std::path::Path) {
        let openclaw_sessions = base.join(".openclaw/agents/main/sessions");
        fs::create_dir_all(&openclaw_sessions).unwrap();
        for name in [
            "session-backup.jsonl.pre-doctor-openai-codex-repair-2026-07-01T15-35-38-171Z.bak",
            "session-broken.jsonl.broken-empty-input-20260428T0728Z",
            // A backup whose repair name happens to mention json is still a
            // transcript; only a suffix that *ends* in .json is metadata.
            "session-json.jsonl.pre-doctor-json-shape-repair-2026-07-01T15-35-38-171Z.bak",
            "session-abc.jsonl.codex-app-server.json.migrated",
            "session-abc.jsonl.codex-app-server.json",
        ] {
            File::create(openclaw_sessions.join(name)).unwrap();
        }
    }

    fn setup_mock_roocode_dir(base: &std::path::Path) {
        let tasks = "User/globalStorage/rooveterinaryinc.roo-cline/tasks";
        for (root, task) in [
            (".config/Code", "task-local"),
            ("Library/Application Support/Code", "task-macos"),
            ("AppData/Roaming/Code", "task-windows"),
            (".vscode-server/data", "task-server"),
        ] {
            let task_dir = base.join(root).join(tasks).join(task);
            fs::create_dir_all(&task_dir).unwrap();
            File::create(task_dir.join("ui_messages.json")).unwrap();
        }
    }

    fn setup_mock_kilocode_dir(base: &std::path::Path) {
        let tasks = "User/globalStorage/kilocode.kilo-code/tasks";
        for (root, task) in [
            (".config/Code", "task-local"),
            ("Library/Application Support/Code", "task-macos"),
            ("AppData/Roaming/Code", "task-windows"),
            (".vscode-server/data", "task-server"),
        ] {
            let task_dir = base.join(root).join(tasks).join(task);
            fs::create_dir_all(&task_dir).unwrap();
            File::create(task_dir.join("ui_messages.json")).unwrap();
        }
    }

    fn setup_mock_cline_dir(base: &std::path::Path) {
        let local =
            base.join(".config/Code/User/globalStorage/saoudrizwan.claude-dev/tasks/task-local");
        let macos = base.join(
            "Library/Application Support/Code/User/globalStorage/saoudrizwan.claude-dev/tasks/task-macos",
        );
        let windows = base.join(
            "AppData/Roaming/Code/User/globalStorage/saoudrizwan.claude-dev/tasks/task-windows",
        );
        let server = base.join(
            ".vscode-server/data/User/globalStorage/saoudrizwan.claude-dev/tasks/task-server",
        );
        fs::create_dir_all(&local).unwrap();
        fs::create_dir_all(&macos).unwrap();
        fs::create_dir_all(&windows).unwrap();
        fs::create_dir_all(&server).unwrap();
        File::create(local.join("ui_messages.json")).unwrap();
        File::create(macos.join("ui_messages.json")).unwrap();
        File::create(windows.join("ui_messages.json")).unwrap();
        File::create(server.join("ui_messages.json")).unwrap();
    }

    fn setup_mock_cline_cli_dir(data_dir: &std::path::Path) {
        setup_mock_cline_cli_session_root(&data_dir.join("sessions"));
    }

    fn setup_mock_cline_cli_session_root(sessions_root: &std::path::Path) {
        let sessions = sessions_root.join("cli-session");
        fs::create_dir_all(&sessions).unwrap();
        File::create(sessions.join("cli-session.messages.json")).unwrap();
    }

    fn setup_mock_crush_registry(registry_path: &Path, projects_json: &str) {
        fs::create_dir_all(registry_path.parent().unwrap()).unwrap();
        fs::write(registry_path, projects_json).unwrap();
    }

    #[test]
    #[serial]
    fn test_headless_roots_default() {
        let previous = std::env::var("TOKSCALE_HEADLESS_DIR").ok();
        unsafe { std::env::remove_var("TOKSCALE_HEADLESS_DIR") };

        let home = "/tmp/tokscale-test-home";
        let roots = headless_roots(home);
        let config_root = PathBuf::from(join_native(home, ".config/tokscale/headless"));
        let mac_root = PathBuf::from(format!(
            "{}/Library/Application Support/tokscale/headless",
            home
        ));

        assert_eq!(roots.len(), 2);
        assert!(roots.contains(&config_root));
        assert!(roots.contains(&mac_root));

        restore_env("TOKSCALE_HEADLESS_DIR", previous);
    }

    #[test]
    #[serial]
    fn test_headless_roots_override() {
        let previous = std::env::var("TOKSCALE_HEADLESS_DIR").ok();
        unsafe { std::env::set_var("TOKSCALE_HEADLESS_DIR", "/custom/headless") };

        let roots = headless_roots("/tmp/home");
        assert_eq!(roots, vec![PathBuf::from("/custom/headless")]);

        restore_env("TOKSCALE_HEADLESS_DIR", previous);
    }

    #[test]
    #[serial]
    fn test_headless_roots_treat_empty_env_override_as_unset() {
        let mut env = EnvGuard::capture(&["TOKSCALE_HEADLESS_DIR"]);
        env.set("TOKSCALE_HEADLESS_DIR", "");

        let roots = headless_roots("/tmp/home");
        assert_eq!(roots, headless_roots_with_env_strategy("/tmp/home", false));
        assert!(roots.iter().all(|root| !root.as_os_str().is_empty()));
    }

    #[test]
    #[serial]
    fn test_headless_roots_ignore_env_override_when_disabled() {
        let previous = std::env::var("TOKSCALE_HEADLESS_DIR").ok();
        unsafe { std::env::set_var("TOKSCALE_HEADLESS_DIR", "/custom/headless") };

        let roots = headless_roots_with_env_strategy("/tmp/home", false);
        assert_eq!(
            roots,
            vec![
                PathBuf::from("/tmp/home/.config/tokscale/headless"),
                PathBuf::from("/tmp/home/Library/Application Support/tokscale/headless")
            ]
        );

        restore_env("TOKSCALE_HEADLESS_DIR", previous);
    }

    #[test]
    #[serial]
    fn test_scan_all_clients_opencode() {
        let previous_xdg = std::env::var("XDG_DATA_HOME").ok();

        let dir = TempDir::new().unwrap();
        let home = dir.path();
        setup_mock_opencode_dir(home);

        // Set XDG_DATA_HOME for the test
        unsafe { std::env::set_var("XDG_DATA_HOME", home.join(".local/share")) };

        let result = scan_without_extra_dirs(home.to_str().unwrap(), &["opencode".to_string()]);
        assert_eq!(result.get(ClientId::OpenCode).len(), 1);
        assert!(result.get(ClientId::Claude).is_empty());
        assert!(result.get(ClientId::Codex).is_empty());
        assert!(result.get(ClientId::Gemini).is_empty());

        restore_env("XDG_DATA_HOME", previous_xdg);
    }

    #[test]
    #[serial]
    fn test_scan_all_clients_opencode_home_override_ignores_xdg_env() {
        let previous_xdg = std::env::var("XDG_DATA_HOME").ok();

        let dir = TempDir::new().unwrap();
        let home = dir.path().join("target-home");
        let conflicting_xdg = dir.path().join("conflicting-xdg");
        setup_mock_opencode_dir(&home);
        fs::create_dir_all(&conflicting_xdg).unwrap();

        unsafe { std::env::set_var("XDG_DATA_HOME", &conflicting_xdg) };

        let result = scan_all_clients_with_env_strategy(
            home.to_str().unwrap(),
            &["opencode".to_string()],
            false,
        );
        assert_eq!(result.get(ClientId::OpenCode).len(), 1);
        assert_eq!(
            result.opencode_json_dir,
            Some(home.join(".local/share/opencode/storage/message"))
        );

        restore_env("XDG_DATA_HOME", previous_xdg);
    }

    #[test]
    fn test_is_opencode_db_filename_accepts_default_and_channel_variants() {
        // Default channel (`latest`/`beta`) and explicit-disable use this name.
        assert!(is_opencode_db_filename("opencode.db"));
        // Channel-suffixed dbs, drawn from opencode's `[a-zA-Z0-9._-]`
        // character class in getChannelPath.
        assert!(is_opencode_db_filename("opencode-stable.db"));
        assert!(is_opencode_db_filename("opencode-nightly.db"));
        assert!(is_opencode_db_filename("opencode-canary.db"));
        assert!(is_opencode_db_filename("opencode-local.db"));
        assert!(is_opencode_db_filename("opencode-1.2.3.db"));
        assert!(is_opencode_db_filename("opencode-pr_42.db"));
    }

    #[test]
    fn test_is_opencode_db_filename_rejects_sidecars_and_unrelated_files() {
        // WAL/SHM/journal sidecar files share the prefix — must be ignored
        // so we don't try to "parse" them.
        assert!(!is_opencode_db_filename("opencode.db-wal"));
        assert!(!is_opencode_db_filename("opencode.db-shm"));
        assert!(!is_opencode_db_filename("opencode.db-journal"));
        assert!(!is_opencode_db_filename("opencode-stable.db-wal"));
        // Unrelated / malformed names.
        assert!(!is_opencode_db_filename("opencode"));
        assert!(!is_opencode_db_filename("opencode-.db"));
        assert!(!is_opencode_db_filename("opencode_stable.db"));
        assert!(!is_opencode_db_filename("opencode-stable/beta.db"));
        assert!(!is_opencode_db_filename("auth.json"));
        assert!(!is_opencode_db_filename("other.db"));
    }

    #[test]
    fn test_is_micode_db_filename_accepts_default_and_channel_rejects_sidecars() {
        // Default and channel-suffixed db names are accepted.
        assert!(is_micode_db_filename("mimocode.db"));
        assert!(is_micode_db_filename("mimocode-stable.db"));
        assert!(is_micode_db_filename("mimocode-nightly.db"));
        // WAL/SHM sidecar files share the prefix — must be ignored.
        assert!(!is_micode_db_filename("mimocode.db-wal"));
        assert!(!is_micode_db_filename("mimocode.db-shm"));
    }

    #[test]
    fn test_discover_micode_dbs_in_dirs_unions_xdg_and_orca_roots() {
        let dir = TempDir::new().unwrap();
        // Primary XDG location.
        let xdg_dir = dir.path().join(".local/share/mimocode");
        fs::create_dir_all(&xdg_dir).unwrap();
        let xdg_db = xdg_dir.join("mimocode.db");
        fs::write(&xdg_db, b"").unwrap();

        // orca hook-sandbox location, holding both the default db and a
        // channel-suffixed one that the XDG root is missing.
        let orca_dir = dir
            .path()
            .join("Library/Application Support/orca/mimocode-hooks/shared/data");
        fs::create_dir_all(&orca_dir).unwrap();
        let orca_db = orca_dir.join("mimocode.db");
        let orca_channel_db = orca_dir.join("mimocode-nightly.db");
        fs::write(&orca_db, b"").unwrap();
        fs::write(&orca_channel_db, b"").unwrap();
        // Sidecar files must be ignored across both roots.
        fs::write(orca_dir.join("mimocode.db-wal"), b"").unwrap();

        let dbs = discover_micode_dbs_in_dirs([xdg_dir, orca_dir]);

        assert!(dbs.contains(&xdg_db), "XDG db should be discovered");
        assert!(dbs.contains(&orca_db), "orca db should be discovered");
        assert!(
            dbs.contains(&orca_channel_db),
            "orca channel db should be discovered"
        );
        assert_eq!(dbs.len(), 3, "no sidecar files, no missed dbs");
    }

    #[test]
    fn test_discover_micode_dbs_in_dirs_collapses_same_file_via_symlink() {
        // A symlink making two roots resolve to the same file must not yield the
        // db twice, or its non-embedded-id messages would be double-counted.
        let dir = TempDir::new().unwrap();
        let real_dir = dir.path().join("real/mimocode");
        fs::create_dir_all(&real_dir).unwrap();
        let real_db = real_dir.join("mimocode.db");
        fs::write(&real_db, b"").unwrap();

        let link_dir = dir.path().join("linked");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&real_dir, &link_dir).unwrap();
        #[cfg(not(unix))]
        std::os::windows::fs::symlink_dir(&real_dir, &link_dir).unwrap();

        let dbs = discover_micode_dbs_in_dirs([real_dir, link_dir]);
        assert_eq!(dbs.len(), 1, "symlinked duplicate must collapse to one db");
    }

    #[test]
    fn test_discover_opencode_dbs_finds_multiple_channels_and_skips_sidecars() {
        let dir = TempDir::new().unwrap();
        let data_dir = dir.path().join("opencode");
        fs::create_dir_all(&data_dir).unwrap();

        // Real dbs for two channels running side by side — the case from
        // junhoyeo/tokscale#387.
        File::create(data_dir.join("opencode.db")).unwrap();
        File::create(data_dir.join("opencode-stable.db")).unwrap();
        // SQLite WAL/SHM sidecars that must not be treated as dbs.
        File::create(data_dir.join("opencode.db-wal")).unwrap();
        File::create(data_dir.join("opencode.db-shm")).unwrap();
        File::create(data_dir.join("opencode-stable.db-wal")).unwrap();
        // Unrelated files that live in the same dir.
        File::create(data_dir.join("auth.json")).unwrap();

        let found = discover_opencode_dbs(&data_dir);
        let names: Vec<String> = found
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec!["opencode-stable.db", "opencode.db"]);
    }

    #[test]
    fn test_discover_opencode_dbs_returns_empty_for_missing_dir() {
        let dir = TempDir::new().unwrap();
        let missing = dir.path().join("does-not-exist");
        assert!(discover_opencode_dbs(&missing).is_empty());
    }

    #[test]
    fn test_merge_user_opencode_db_paths_picks_up_path_outside_xdg() {
        // Simulate `OPENCODE_DB=/arbitrary/abs/path/custom.db` upstream:
        // the file is a real opencode db but lives outside
        // `~/.local/share/opencode`, so auto-discovery never sees it.
        let dir = TempDir::new().unwrap();
        let outside = dir.path().join("somewhere-else");
        fs::create_dir_all(&outside).unwrap();
        let user_db = outside.join("opencode.db");
        File::create(&user_db).unwrap();

        let mut discovered: Vec<PathBuf> = Vec::new();
        merge_user_opencode_db_paths(&mut discovered, std::slice::from_ref(&user_db));

        assert_eq!(discovered, vec![user_db]);
    }

    #[test]
    fn test_merge_user_opencode_db_paths_skips_nonexistent_and_sidecars() {
        let dir = TempDir::new().unwrap();
        let real = dir.path().join("opencode-stable.db");
        File::create(&real).unwrap();
        let wal = dir.path().join("opencode-stable.db-wal");
        File::create(&wal).unwrap();
        let missing = dir.path().join("opencode-missing.db"); // never created

        let mut discovered: Vec<PathBuf> = Vec::new();
        merge_user_opencode_db_paths(
            &mut discovered,
            &[real.clone(), wal.clone(), missing.clone()],
        );

        // Nonexistent path: silently skipped so stale config can't break a scan.
        // Sidecar path: rejected by is_opencode_db_filename.
        assert_eq!(discovered, vec![real]);
    }

    #[test]
    fn test_merge_user_opencode_db_paths_dedups_against_auto_discovered() {
        let dir = TempDir::new().unwrap();
        let shared = dir.path().join("opencode.db");
        File::create(&shared).unwrap();

        // User explicitly lists a path that auto-discovery also found —
        // must not double-parse the same sqlite file.
        let mut discovered: Vec<PathBuf> = vec![shared.clone()];
        merge_user_opencode_db_paths(&mut discovered, std::slice::from_ref(&shared));

        assert_eq!(discovered, vec![shared]);
    }

    #[test]
    fn test_scanner_settings_deserialize_from_json_camel_case() {
        // This is the contract the CLI's settings.json relies on: the
        // field is `opencodeDbPaths`, and an empty object or missing key
        // must round-trip to Default without erroring.
        let json = r#"{
            "opencodeDbPaths": ["/one/opencode.db", "/two/opencode-stable.db"]
        }"#;
        let parsed: ScannerSettings = serde_json::from_str(json).unwrap();
        assert_eq!(parsed.opencode_db_paths.len(), 2);
        assert_eq!(
            parsed.opencode_db_paths[0],
            PathBuf::from("/one/opencode.db")
        );
        assert_eq!(
            parsed.opencode_db_paths[1],
            PathBuf::from("/two/opencode-stable.db")
        );

        let empty: ScannerSettings = serde_json::from_str("{}").unwrap();
        assert!(empty.opencode_db_paths.is_empty());
    }

    #[test]
    fn test_scanner_settings_deserialize_extra_scan_paths_camel_case() {
        let json = r#"{
            "extraScanPaths": {
                "codex": [
                    "/tmp/project-a/.codex/sessions",
                    "/tmp/project-b/.codex/archived_sessions"
                ],
                "gemini": ["/tmp/imports/gemini/tmp"]
            }
        }"#;

        let parsed: ScannerSettings = serde_json::from_str(json).unwrap();
        let serialized = serde_json::to_value(&parsed).unwrap();

        assert_eq!(
            serialized["extraScanPaths"]["codex"][0],
            serde_json::json!("/tmp/project-a/.codex/sessions")
        );
        assert_eq!(
            serialized["extraScanPaths"]["codex"][1],
            serde_json::json!("/tmp/project-b/.codex/archived_sessions")
        );
        assert_eq!(
            serialized["extraScanPaths"]["gemini"][0],
            serde_json::json!("/tmp/imports/gemini/tmp")
        );
    }

    #[test]
    #[serial]
    fn test_scan_all_clients_with_scanner_settings_merges_user_path() {
        let dir = TempDir::new().unwrap();
        let home = dir.path();
        // Auto-discoverable channel db inside the default data dir.
        let data_dir = home.join(".local/share/opencode");
        fs::create_dir_all(&data_dir).unwrap();
        File::create(data_dir.join("opencode-stable.db")).unwrap();

        // User-configured db living outside XDG_DATA_HOME, the way an
        // `OPENCODE_DB=/abs/path/opencode.db` user would have it.
        let outside_dir = home.join("elsewhere");
        fs::create_dir_all(&outside_dir).unwrap();
        let outside_db = outside_dir.join("opencode.db");
        File::create(&outside_db).unwrap();

        let settings = ScannerSettings {
            opencode_db_paths: vec![outside_db.clone()],
            ..Default::default()
        };
        let result = scan_all_clients_with_scanner_settings(
            home.to_str().unwrap(),
            &["opencode".to_string()],
            false,
            &settings,
        );

        // Both paths must appear — the auto-discovered stable db and the
        // user-configured outside-XDG db.
        let names: Vec<String> = result
            .opencode_dbs
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert!(
            names.iter().any(|n| n == "opencode-stable.db"),
            "expected auto-discovered opencode-stable.db, got {names:?}"
        );
        assert!(
            result.opencode_dbs.iter().any(|p| p == &outside_db),
            "expected user-configured {} in {:?}",
            outside_db.display(),
            result.opencode_dbs
        );
    }

    #[test]
    #[serial]
    fn test_scan_all_clients_with_scanner_settings_merges_settings_extra_paths() {
        let dir = TempDir::new().unwrap();
        let home = dir.path();

        let default_root = home.join(".codex/sessions");
        fs::create_dir_all(&default_root).unwrap();
        File::create(default_root.join("default.jsonl")).unwrap();

        let extra_root = home.join("workspace/project-a/.codex/sessions");
        fs::create_dir_all(&extra_root).unwrap();
        File::create(extra_root.join("extra.jsonl")).unwrap();

        let settings: ScannerSettings = serde_json::from_value(serde_json::json!({
            "extraScanPaths": {
                "codex": [extra_root]
            }
        }))
        .unwrap();

        let result = scan_all_clients_with_scanner_settings(
            home.to_str().unwrap(),
            &["codex".to_string()],
            false,
            &settings,
        );

        assert_eq!(result.get(ClientId::Codex).len(), 2);
    }

    #[cfg(target_os = "windows")]
    #[test]
    #[serial]
    fn test_scan_all_clients_discovers_devin_cli_appdata_database() {
        let previous_app_data = std::env::var("APPDATA").ok();
        let dir = TempDir::new().unwrap();
        let home = dir.path();
        let app_data = home.join("appdata");
        let app_data_db = app_data.join("devin/cli/sessions.db");
        fs::create_dir_all(app_data_db.parent().unwrap()).unwrap();
        File::create(&app_data_db).unwrap();
        unsafe { std::env::set_var("APPDATA", &app_data) };

        let result = scan_all_clients_with_scanner_settings(
            home.to_str().unwrap(),
            &["devin-cli".to_string()],
            true,
            &ScannerSettings::default(),
        );

        restore_env("APPDATA", previous_app_data);
        assert!(
            result.devin_dbs.contains(&app_data_db),
            "expected Windows AppData database in {:?}",
            result.devin_dbs
        );
    }

    #[test]
    fn test_scan_all_clients_with_scanner_settings_discovers_devin_cli_extra_databases() {
        let dir = TempDir::new().unwrap();
        let home = dir.path();

        let default_db = home.join(".local/share/devin/cli/sessions.db");
        fs::create_dir_all(default_db.parent().unwrap()).unwrap();
        File::create(&default_db).unwrap();

        let extra_root = home.join("imports/devin");
        let extra_db = extra_root.join("profile/sessions.db");
        fs::create_dir_all(extra_db.parent().unwrap()).unwrap();
        File::create(&extra_db).unwrap();

        let settings: ScannerSettings = serde_json::from_value(serde_json::json!({
            "extraScanPaths": {
                "devin-cli": [extra_root]
            }
        }))
        .unwrap();
        let result = scan_all_clients_with_scanner_settings(
            home.to_str().unwrap(),
            &["devin-cli".to_string()],
            false,
            &settings,
        );

        assert_eq!(result.devin_dbs, vec![default_db, extra_db]);
        assert!(
            result.get(ClientId::DevinCli).is_empty(),
            "Devin SQLite databases should use the dedicated scan result"
        );
    }

    #[test]
    fn test_scan_all_clients_with_scanner_settings_discovers_bb_extra_databases() {
        let dir = TempDir::new().unwrap();
        let home = dir.path();

        let default_db = home.join(".bb/bb.db");
        fs::create_dir_all(default_db.parent().unwrap()).unwrap();
        File::create(&default_db).unwrap();

        let extra_dir = home.join("custom/bb_instance");
        let extra_db = extra_dir.join("bb.db");
        fs::create_dir_all(&extra_dir).unwrap();
        File::create(&extra_db).unwrap();

        let direct_file = home.join("archive/isolated.db");
        fs::create_dir_all(direct_file.parent().unwrap()).unwrap();
        File::create(&direct_file).unwrap();

        let settings: ScannerSettings = serde_json::from_value(serde_json::json!({
            "extraScanPaths": {
                "bb": [extra_dir, direct_file]
            }
        }))
        .unwrap();
        let result = scan_all_clients_with_scanner_settings(
            home.to_str().unwrap(),
            &["bb".to_string()],
            false,
            &settings,
        );

        assert_eq!(result.bb_dbs.len(), 3);
        assert!(result.bb_dbs.contains(&default_db));
        assert!(result.bb_dbs.contains(&extra_db));
        assert!(result.bb_dbs.contains(&direct_file));
    }

    #[test]
    fn test_devin_desktop_scan_includes_configured_cli_lookup_databases() {
        let dir = TempDir::new().unwrap();
        let home = dir.path();
        let extra_root = home.join("imports/devin");
        let extra_db = extra_root.join("profile/sessions.db");
        fs::create_dir_all(extra_db.parent().unwrap()).unwrap();
        File::create(&extra_db).unwrap();

        let settings: ScannerSettings = serde_json::from_value(serde_json::json!({
            "extraScanPaths": {
                "devin-cli": [extra_root]
            }
        }))
        .unwrap();
        let result = scan_all_clients_with_scanner_settings(
            home.to_str().unwrap(),
            &["devin-desktop".to_string()],
            false,
            &settings,
        );

        assert_eq!(result.devin_dbs, vec![extra_db]);
    }

    #[test]
    fn test_scan_all_clients_discovers_devin_cli_session_logs_and_metas() {
        let dir = TempDir::new().unwrap();
        let home = dir.path();

        // Default XDG location with NO legacy sessions.db present.
        let default_session = home.join(".local/share/devin/cli/sessions/sess-default");
        fs::create_dir_all(&default_session).unwrap();
        let default_log = default_session.join("log.jsonl");
        let default_meta = default_session.join("meta.json");
        File::create(&default_log).unwrap();
        File::create(&default_meta).unwrap();

        // Unrelated log.jsonl outside `sessions/<id>/` with no sibling meta.json must be ignored.
        let debug_dir = home.join(".local/share/devin/cli/debug");
        fs::create_dir_all(&debug_dir).unwrap();
        File::create(debug_dir.join("log.jsonl")).unwrap();

        // Windows AppData fallback layout.
        let win_session = home.join("AppData/Roaming/devin/cli/sessions/sess-win");
        fs::create_dir_all(&win_session).unwrap();
        let win_log = win_session.join("log.jsonl");
        let win_meta = win_session.join("meta.json");
        File::create(&win_log).unwrap();
        File::create(&win_meta).unwrap();

        // Extra scan paths: cli root, single session dir, and direct log.jsonl path.
        let extra_cli_root = home.join("imports/devin-extra");
        let extra_s1 = extra_cli_root.join("sessions/sess-extra-1");
        fs::create_dir_all(&extra_s1).unwrap();
        let extra_s1_log = extra_s1.join("log.jsonl");
        let extra_s1_meta = extra_s1.join("meta.json");
        File::create(&extra_s1_log).unwrap();
        File::create(&extra_s1_meta).unwrap();

        let direct_session_dir = home.join("standalone-session");
        fs::create_dir_all(&direct_session_dir).unwrap();
        let direct_log = direct_session_dir.join("log.jsonl");
        let direct_meta = direct_session_dir.join("meta.json");
        File::create(&direct_log).unwrap();
        File::create(&direct_meta).unwrap();

        let settings: ScannerSettings = serde_json::from_value(serde_json::json!({
            "extraScanPaths": {
                "devin-cli": [extra_cli_root, direct_log]
            }
        }))
        .unwrap();

        let result = scan_all_clients_with_scanner_settings(
            home.to_str().unwrap(),
            &["devin-cli".to_string()],
            false,
            &settings,
        );

        assert!(result.devin_dbs.is_empty());
        assert_eq!(result.devin_session_logs.len(), 4);
        assert!(result.devin_session_logs.contains(&default_log));
        assert!(result.devin_session_logs.contains(&win_log));
        assert!(result.devin_session_logs.contains(&extra_s1_log));
        assert!(result.devin_session_logs.contains(&direct_log));
        assert_eq!(result.devin_session_metas.len(), 4);
        assert!(result.devin_session_metas.contains(&default_meta));
        assert!(result.devin_session_metas.contains(&win_meta));
        assert!(result.devin_session_metas.contains(&extra_s1_meta));
        assert!(result.devin_session_metas.contains(&direct_meta));
        assert!(
            result.get(ClientId::DevinCli).is_empty(),
            "Devin CLI session logs should use dedicated ScanResult fields"
        );

        // Desktop-only scan must still discover CLI session metas for lookup.
        let desktop_only = scan_all_clients_with_scanner_settings(
            home.to_str().unwrap(),
            &["devin-desktop".to_string()],
            false,
            &settings,
        );
        assert_eq!(desktop_only.devin_session_metas.len(), 4);
        assert!(desktop_only.devin_lookup_paths().contains(&default_meta));
    }

    #[test]
    fn test_scan_all_clients_discovers_devin_desktop_acp_messages_sqlite_and_legacy_ndjson() {
        let dir = TempDir::new().unwrap();
        let home = dir.path();

        let mac_events = home.join("Library/Application Support/Devin/User/acp-events");
        let mac_messages = home.join("Library/Application Support/Devin/User/acp-messages");
        let linux_messages = home.join(".config/devin/User/acp-messages");
        fs::create_dir_all(&mac_events).unwrap();
        fs::create_dir_all(&mac_messages).unwrap();
        fs::create_dir_all(&linux_messages).unwrap();

        let legacy_ndjson = mac_events.join("legacy-session.ndjson");
        let mac_db = mac_messages.join("0123456789abcdef0123456789abcdef01234567.db");
        let mac_db_wal = mac_messages.join("0123456789abcdef0123456789abcdef01234567.db-wal");
        let mac_db_shm = mac_messages.join("0123456789abcdef0123456789abcdef01234567.db-shm");
        let linux_db = linux_messages.join("fedcba9876543210fedcba9876543210fedcba98.db");
        File::create(&legacy_ndjson).unwrap();
        File::create(&mac_db).unwrap();
        File::create(&mac_db_wal).unwrap();
        File::create(&mac_db_shm).unwrap();
        File::create(&linux_db).unwrap();

        let result = scan_all_clients_with_scanner_settings(
            home.to_str().unwrap(),
            &["devin-desktop".to_string()],
            false,
            &ScannerSettings::default(),
        );

        let files = result.get(ClientId::DevinDesktop);
        assert_eq!(files.len(), 3, "unexpected desktop files: {files:?}");
        let canonical_files: HashSet<PathBuf> = files
            .iter()
            .map(|path| fs::canonicalize(path).unwrap())
            .collect();
        assert!(canonical_files.contains(&fs::canonicalize(&legacy_ndjson).unwrap()));
        assert!(canonical_files.contains(&fs::canonicalize(&mac_db).unwrap()));
        assert!(canonical_files.contains(&fs::canonicalize(&linux_db).unwrap()));
        assert!(!canonical_files.contains(&fs::canonicalize(&mac_db_wal).unwrap()));
        assert!(!canonical_files.contains(&fs::canonicalize(&mac_db_shm).unwrap()));
    }

    #[test]
    #[serial]
    fn test_scan_all_clients_with_scanner_settings_merges_hermes_extra_profile_db() {
        let dir = TempDir::new().unwrap();
        let home = dir.path();

        let default_dir = home.join(".hermes");
        fs::create_dir_all(&default_dir).unwrap();
        let default_db = default_dir.join("state.db");
        File::create(&default_db).unwrap();

        let profile_dir = home.join(".hermes/profiles/director_planning");
        fs::create_dir_all(&profile_dir).unwrap();
        let profile_db = profile_dir.join("state.db");
        File::create(&profile_db).unwrap();

        let settings: ScannerSettings = serde_json::from_value(serde_json::json!({
            "extraScanPaths": {
                "hermes": [
                    profile_dir,
                    profile_db
                ]
            }
        }))
        .unwrap();

        let result = scan_all_clients_with_scanner_settings(
            home.to_str().unwrap(),
            &["hermes".to_string()],
            false,
            &settings,
        );

        assert_eq!(result.hermes_db.as_ref(), Some(&default_db));
        assert_eq!(result.hermes_db_paths(), vec![default_db, profile_db]);
    }

    #[test]
    #[serial]
    fn test_scan_all_clients_with_scanner_settings_auto_discovers_hermes_profile_dbs() {
        let dir = TempDir::new().unwrap();
        let home = dir.path();

        let default_dir = home.join(".hermes");
        fs::create_dir_all(&default_dir).unwrap();
        let default_db = default_dir.join("state.db");
        File::create(&default_db).unwrap();

        let profile_a_dir = home.join(".hermes/profiles/director_planning");
        fs::create_dir_all(&profile_a_dir).unwrap();
        let profile_a_db = profile_a_dir.join("state.db");
        File::create(&profile_a_db).unwrap();

        let profile_b_dir = home.join(".hermes/profiles/research");
        fs::create_dir_all(&profile_b_dir).unwrap();
        let profile_b_db = profile_b_dir.join("state.db");
        File::create(&profile_b_db).unwrap();

        // Shallow discovery should not pick up arbitrary nested state.db files.
        let nested_dir = home.join(".hermes/profiles/research/archive");
        fs::create_dir_all(&nested_dir).unwrap();
        File::create(nested_dir.join("state.db")).unwrap();

        let result = scan_all_clients_with_scanner_settings(
            home.to_str().unwrap(),
            &["hermes".to_string()],
            false,
            &ScannerSettings::default(),
        );

        assert_eq!(result.hermes_db.as_ref(), Some(&default_db));
        assert_eq!(
            result.hermes_db_paths(),
            vec![default_db, profile_a_db, profile_b_db]
        );
    }

    #[test]
    #[serial]
    fn test_scan_all_clients_with_scanner_settings_auto_discovers_hermes_profiles_without_default_db(
    ) {
        let dir = TempDir::new().unwrap();
        let home = dir.path();

        let profile_dir = home.join(".hermes/profiles/research");
        fs::create_dir_all(&profile_dir).unwrap();
        let profile_db = profile_dir.join("state.db");
        File::create(&profile_db).unwrap();

        let result = scan_all_clients_with_scanner_settings(
            home.to_str().unwrap(),
            &["hermes".to_string()],
            false,
            &ScannerSettings::default(),
        );

        assert_eq!(result.hermes_db, None);
        assert_eq!(result.hermes_db_paths(), vec![profile_db]);
    }

    #[test]
    #[serial]
    fn test_scan_all_clients_with_scanner_settings_auto_discovers_hermes_profiles_under_env_home() {
        let mut env = EnvGuard::capture(&["HERMES_HOME", "TOKSCALE_EXTRA_DIRS"]);
        env.remove("TOKSCALE_EXTRA_DIRS");
        let dir = TempDir::new().unwrap();
        let home = dir.path();
        let hermes_home = home.join("custom-hermes-home");

        fs::create_dir_all(&hermes_home).unwrap();
        let default_db = hermes_home.join("state.db");
        File::create(&default_db).unwrap();

        let profile_dir = hermes_home.join("profiles/research");
        fs::create_dir_all(&profile_dir).unwrap();
        let profile_db = profile_dir.join("state.db");
        File::create(&profile_db).unwrap();

        env.set("HERMES_HOME", &hermes_home);
        let result = scan_all_clients_with_scanner_settings(
            home.to_str().unwrap(),
            &["hermes".to_string()],
            true,
            &ScannerSettings::default(),
        );

        assert_eq!(result.hermes_db.as_ref(), Some(&default_db));
        assert_eq!(result.hermes_db_paths(), vec![default_db, profile_db]);
    }

    #[test]
    #[serial]
    fn test_scan_all_clients_with_scanner_settings_profile_scoped_hermes_home_isolates_to_own_profile(
    ) {
        // Data-isolation guarantee: a profile-scoped `HERMES_HOME` must NOT pull
        // in sibling profiles under `<root>/profiles/*` or the default profile at
        // `<root>/state.db`. Only the scoped profile's own `state.db` is scanned.
        let mut env = EnvGuard::capture(&["HERMES_HOME", "TOKSCALE_EXTRA_DIRS"]);
        env.remove("TOKSCALE_EXTRA_DIRS");
        let dir = TempDir::new().unwrap();
        let home = dir.path();

        let profile_root = home.join(".hermes/profiles");
        let default_db = home.join(".hermes/state.db");
        fs::create_dir_all(default_db.parent().unwrap()).unwrap();
        File::create(&default_db).unwrap();

        let coder_dir = profile_root.join("coder");
        fs::create_dir_all(&coder_dir).unwrap();
        let coder_db = coder_dir.join("state.db");
        File::create(&coder_db).unwrap();

        let research_dir = profile_root.join("research");
        fs::create_dir_all(&research_dir).unwrap();
        let research_db = research_dir.join("state.db");
        File::create(&research_db).unwrap();

        // Profile-scoped homes must also not scan `<active-profile>/profiles`.
        let nested_dir = coder_dir.join("profiles/archived");
        fs::create_dir_all(&nested_dir).unwrap();
        File::create(nested_dir.join("state.db")).unwrap();

        env.set("HERMES_HOME", &coder_dir);
        let result = scan_all_clients_with_scanner_settings(
            home.to_str().unwrap(),
            &["hermes".to_string()],
            true,
            &ScannerSettings::default(),
        );

        assert_eq!(result.hermes_db.as_ref(), Some(&coder_db));
        assert_eq!(result.hermes_db_paths(), vec![coder_db.clone()]);
        assert!(
            !result.hermes_db_paths().contains(&research_db),
            "profile-scoped HERMES_HOME must not discover sibling profiles"
        );
        assert!(
            !result.hermes_db_paths().contains(&default_db),
            "profile-scoped HERMES_HOME must not discover the default profile"
        );
    }

    #[test]
    #[serial]
    fn test_scan_all_clients_with_scanner_settings_discovers_hermes_windows_local_appdata_home() {
        // Native Windows root: Hermes stores its home under
        // `%LOCALAPPDATA%\hermes` (literal `<home>/AppData/Local/hermes`). Run
        // with env roots disabled so this exercises the cross-platform
        // `AppData/Local` fallback, mirroring the Crush LOCALAPPDATA tests.
        let previous_hermes_home = std::env::var("HERMES_HOME").ok();
        let previous_local_app_data = std::env::var("LOCALAPPDATA").ok();
        unsafe { std::env::remove_var("HERMES_HOME") };
        unsafe { std::env::remove_var("LOCALAPPDATA") };

        let dir = TempDir::new().unwrap();
        let home = dir.path();

        let windows_home = home.join("AppData/Local/hermes");
        fs::create_dir_all(&windows_home).unwrap();
        let default_db = windows_home.join("state.db");
        File::create(&default_db).unwrap();

        let profile_dir = windows_home.join("profiles/research");
        fs::create_dir_all(&profile_dir).unwrap();
        let profile_db = profile_dir.join("state.db");
        File::create(&profile_db).unwrap();

        let result = scan_all_clients_with_scanner_settings(
            home.to_str().unwrap(),
            &["hermes".to_string()],
            false,
            &ScannerSettings::default(),
        );

        restore_env("HERMES_HOME", previous_hermes_home);
        restore_env("LOCALAPPDATA", previous_local_app_data);

        assert_eq!(result.hermes_db.as_ref(), Some(&default_db));
        assert_eq!(result.hermes_db_paths(), vec![default_db, profile_db]);
    }

    #[test]
    fn test_scan_all_clients_with_scanner_settings_discovers_zed_windows_local_appdata_home() {
        let dir = TempDir::new().unwrap();
        let home = dir.path();

        let windows_threads_dir = home.join("AppData/Local/Zed/threads");
        fs::create_dir_all(&windows_threads_dir).unwrap();
        let threads_db = windows_threads_dir.join("threads.db");
        File::create(&threads_db).unwrap();

        let result = scan_all_clients_with_scanner_settings(
            home.to_str().unwrap(),
            &["zed".to_string()],
            false,
            &ScannerSettings::default(),
        );

        assert_eq!(result.zed_db.as_ref(), Some(&threads_db));
    }

    #[test]
    fn test_scan_all_clients_with_scanner_settings_merges_zed_extra_threads_db() {
        let dir = TempDir::new().unwrap();
        let home = dir.path();

        let windows_threads_dir = home.join("AppData/Local/Zed/threads");
        fs::create_dir_all(&windows_threads_dir).unwrap();
        let threads_db = windows_threads_dir.join("threads.db");
        File::create(&threads_db).unwrap();

        let settings: ScannerSettings = serde_json::from_value(serde_json::json!({
            "extraScanPaths": {
                "zed": [windows_threads_dir]
            }
        }))
        .unwrap();

        let result = scan_all_clients_with_scanner_settings(
            home.to_str().unwrap(),
            &["zed".to_string()],
            false,
            &settings,
        );

        assert_eq!(result.zed_db_paths(), vec![threads_db]);
    }

    #[test]
    #[serial]
    fn test_scan_all_clients_with_scanner_settings_respects_hermes_client_filter() {
        let dir = TempDir::new().unwrap();
        let home = dir.path();

        let profile_dir = home.join(".hermes/profiles/director_planning");
        fs::create_dir_all(&profile_dir).unwrap();
        let profile_db = profile_dir.join("state.db");
        File::create(&profile_db).unwrap();

        let settings: ScannerSettings = serde_json::from_value(serde_json::json!({
            "extraScanPaths": {
                "hermes": [profile_dir]
            }
        }))
        .unwrap();

        let claude_only = scan_all_clients_with_scanner_settings(
            home.to_str().unwrap(),
            &["claude".to_string()],
            true,
            &settings,
        );
        assert!(claude_only.hermes_db_paths().is_empty());

        let hermes_only = scan_all_clients_with_scanner_settings(
            home.to_str().unwrap(),
            &["hermes".to_string()],
            false,
            &settings,
        );
        assert_eq!(hermes_only.hermes_db_paths(), vec![profile_db]);
    }

    fn setup_t3_antigravity_profile(t3_home: &Path, profile: &str) -> PathBuf {
        let conversations = join_native_path(
            t3_home,
            &format!("userdata/providers/antigravity/{profile}/antigravity-acp/conversations"),
        );
        fs::create_dir_all(&conversations).unwrap();
        conversations
    }

    #[test]
    #[serial]
    fn test_antigravity_extension_scans_stable_and_insiders_conversations() {
        let mut env = EnvGuard::capture(&["TOKSCALE_EXTRA_DIRS", "GEMINI_CLI_HOME"]);
        env.remove("TOKSCALE_EXTRA_DIRS");
        env.remove("GEMINI_CLI_HOME");
        let dir = TempDir::new().unwrap();
        let home = dir.path();
        let stable = home.join(".gemini/antigravity/conversations");
        let insiders = home.join(".gemini/antigravity-insiders/conversations");
        fs::create_dir_all(&stable).unwrap();
        fs::create_dir_all(&insiders).unwrap();

        let stable_db = stable.join("stable.db");
        let insiders_db = insiders.join("insiders.db");
        File::create(&stable_db).unwrap();
        File::create(&insiders_db).unwrap();
        for name in ["stable.db-wal", "stable.db-shm", "legacy.pb"] {
            File::create(stable.join(name)).unwrap();
        }

        let result = scan_all_clients_with_env_strategy(
            home.to_str().unwrap(),
            &["antigravity-extension".to_string()],
            true,
        );
        let mut found = result.get(ClientId::AntigravityExtension).clone();
        found.sort_unstable();
        let mut expected = vec![stable_db, insiders_db];
        expected.sort_unstable();
        assert_eq!(found, expected);
    }

    #[test]
    #[serial]
    fn test_antigravity_extension_gemini_cli_home_adds_roots_and_home_isolation() {
        let mut env = EnvGuard::capture(&["TOKSCALE_EXTRA_DIRS", "GEMINI_CLI_HOME"]);
        env.remove("TOKSCALE_EXTRA_DIRS");
        let dir = TempDir::new().unwrap();
        let home = dir.path().join("home");
        let env_gemini_home = dir.path().join("env-gemini");
        env.set("GEMINI_CLI_HOME", &env_gemini_home);

        let mut default_dbs = Vec::new();
        let mut env_dbs = Vec::new();
        for app_dir in ["antigravity", "antigravity-insiders"] {
            let default_root = home.join(".gemini").join(app_dir).join("conversations");
            let env_root = env_gemini_home.join(app_dir).join("conversations");
            fs::create_dir_all(&default_root).unwrap();
            fs::create_dir_all(&env_root).unwrap();
            let default_db = default_root.join("default.db");
            let env_db = env_root.join("env.db");
            File::create(&default_db).unwrap();
            File::create(&env_db).unwrap();
            default_dbs.push(default_db);
            env_dbs.push(env_db);
        }

        let scan = |use_env_roots| {
            let result = scan_all_clients_with_env_strategy(
                home.to_str().unwrap(),
                &["antigravity-extension".to_string()],
                use_env_roots,
            );
            let mut found = result.get(ClientId::AntigravityExtension).clone();
            found.sort_unstable();
            found
        };

        let mut all_dbs = default_dbs.clone();
        all_dbs.extend(env_dbs);
        all_dbs.sort_unstable();
        assert_eq!(scan(true), all_dbs);

        default_dbs.sort_unstable();
        assert_eq!(
            scan(false),
            default_dbs,
            "an explicit --home must ignore GEMINI_CLI_HOME"
        );
    }

    #[test]
    #[serial]
    fn test_antigravity_extension_deduplicates_gemini_cli_home_default_overlap() {
        let mut env = EnvGuard::capture(&["TOKSCALE_EXTRA_DIRS", "GEMINI_CLI_HOME"]);
        env.remove("TOKSCALE_EXTRA_DIRS");
        let dir = TempDir::new().unwrap();
        let home = dir.path();
        env.set("GEMINI_CLI_HOME", home.join(".gemini"));

        let stable_db = home.join(".gemini/antigravity/conversations/stable.db");
        let insiders_db = home.join(".gemini/antigravity-insiders/conversations/insiders.db");
        fs::create_dir_all(stable_db.parent().unwrap()).unwrap();
        fs::create_dir_all(insiders_db.parent().unwrap()).unwrap();
        File::create(&stable_db).unwrap();
        File::create(&insiders_db).unwrap();

        let result = scan_all_clients_with_env_strategy(
            home.to_str().unwrap(),
            &["antigravity-extension".to_string()],
            true,
        );
        let mut found = result.get(ClientId::AntigravityExtension).clone();
        found.sort_unstable();
        let mut expected = vec![stable_db, insiders_db];
        expected.sort_unstable();
        assert_eq!(found, expected, "overlapping Gemini homes must scan once");
    }

    #[test]
    #[serial]
    fn test_t3_antigravity_home_env_override_blank_tilde_and_home_isolation() {
        let home = TempDir::new().unwrap();
        let custom = TempDir::new().unwrap();
        let custom_profile = setup_t3_antigravity_profile(custom.path(), "profile-a");
        let home_profile = setup_t3_antigravity_profile(&home.path().join(".t3"), "profile-b");
        let mut env = EnvGuard::capture(&["T3CODE_HOME"]);
        env.set("T3CODE_HOME", custom.path());
        let enabled = HashSet::from([ClientId::AntigravityCli]);

        assert_eq!(
            built_in_extra_scan_paths_for(home.path().to_str().unwrap(), &enabled, true),
            vec![(ClientId::AntigravityCli, custom_profile)],
            "T3CODE_HOME must relocate the provider root when env roots are enabled"
        );
        assert_eq!(
            built_in_extra_scan_paths_for(home.path().to_str().unwrap(), &enabled, false),
            vec![(ClientId::AntigravityCli, home_profile.clone())],
            "an explicit --home must resolve T3 roots against it and ignore T3CODE_HOME"
        );

        for value in ["", "   "] {
            env.set("T3CODE_HOME", value);
            assert_eq!(
                built_in_extra_scan_paths_for(home.path().to_str().unwrap(), &enabled, true),
                vec![(ClientId::AntigravityCli, home_profile.clone())],
                "blank T3CODE_HOME ({value:?}) must fall back to <home>/.t3"
            );
        }

        let tilde_profile =
            setup_t3_antigravity_profile(&home.path().join("custom-t3"), "profile-c");
        env.set("T3CODE_HOME", "~/custom-t3");
        assert_eq!(
            built_in_extra_scan_paths_for(home.path().to_str().unwrap(), &enabled, true),
            vec![(ClientId::AntigravityCli, tilde_profile)],
            "T3CODE_HOME must expand ~ against the scan home"
        );
    }

    #[test]
    #[serial]
    fn orca_discovery_respects_home_scope_and_skips_non_conversation_data() {
        let mut env = EnvGuard::capture(&["APPDATA", "XDG_CONFIG_HOME", "TOKSCALE_EXTRA_DIRS"]);
        env.remove("TOKSCALE_EXTRA_DIRS");
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home");
        let external = tmp.path().join("config");
        env.set(
            if cfg!(windows) {
                "APPDATA"
            } else {
                "XDG_CONFIG_HOME"
            },
            &external,
        );
        let home_str = home.to_str().unwrap();
        let enabled = HashSet::from([ClientId::AntigravityCli]);
        assert!(orca_conversation_roots(home_str, true).is_empty());
        let mut expected = Vec::new();
        for base in [
            home.join("AppData/Roaming"),
            home.join(".config"),
            home.join("Library/Application Support"),
            external.clone(),
        ] {
            let agent = base.join("orca/agy-sessions/abc123");
            let conversations = agent.join("conversations");
            fs::create_dir_all(&conversations).unwrap();
            fs::write(conversations.join("session.db"), []).unwrap();
            fs::write(agent.join("conversation_summaries.db"), []).unwrap();
            fs::create_dir_all(agent.join("brain/other/conversations")).unwrap();
            fs::write(agent.join("brain/other/conversations/ignored.db"), []).unwrap();
            if base != external {
                expected.push(conversations);
            }
        }
        expected.sort();
        assert_eq!(orca_conversation_roots(home_str, false), expected);
        assert_eq!(
            built_in_extra_scan_paths_for(home_str, &enabled, true).len(),
            expected.len() + usize::from(cfg!(any(windows, target_os = "linux")))
        );
        assert!(built_in_extra_scan_paths_for(home_str, &HashSet::new(), true).is_empty());
        let settings = serde_json::from_value(serde_json::json!({
            "extraScanPaths": {"antigravity-cli":[expected[0]]}
        }))
        .unwrap();
        let scan = scan_all_clients_with_scanner_settings(
            home_str,
            &["antigravity-cli".into()],
            false,
            &settings,
        );
        assert_eq!(scan.get(ClientId::AntigravityCli).len(), 3);
        assert!(scan
            .get(ClientId::AntigravityCli)
            .iter()
            .all(|p| p.ends_with("session.db")));
    }

    #[test]
    #[serial]
    fn test_scan_all_clients_with_scanner_settings_discovers_t3_antigravity_conversation_roots() {
        let mut env = EnvGuard::capture(&["TOKSCALE_EXTRA_DIRS", "GEMINI_CLI_HOME", "T3CODE_HOME"]);
        env.remove("TOKSCALE_EXTRA_DIRS");
        env.remove("T3CODE_HOME");
        let dir = TempDir::new().unwrap();
        let home = dir.path();
        env.set("GEMINI_CLI_HOME", home.join(".gemini"));

        let providers_dir = home.join(".t3/userdata/providers/antigravity");
        let mut conversations = Vec::new();
        for provider in ["provider-a", "provider-b"] {
            let root = providers_dir
                .join(provider)
                .join("antigravity-acp/conversations");
            fs::create_dir_all(&root).unwrap();
            File::create(root.join(format!("{provider}.db"))).unwrap();
            conversations.push(root);
        }

        // Do not mistake deeper transcript or lookalike directories for other
        // provider conversation roots.
        let transcript = providers_dir.join(
            "provider-a/antigravity-acp/brain/run/.system_generated/logs/transcript_full.jsonl",
        );
        fs::create_dir_all(transcript.parent().unwrap()).unwrap();
        File::create(&transcript).unwrap();
        let lookalike = providers_dir.join("provider-a/other-surface/conversations/ignored.db");
        fs::create_dir_all(lookalike.parent().unwrap()).unwrap();
        File::create(&lookalike).unwrap();
        File::create(providers_dir.join("provider-c")).unwrap();

        let settings: ScannerSettings = serde_json::from_value(serde_json::json!({
            "extraScanPaths": {
                // The same root can appear in the new discovery and an older
                // hand-maintained configuration; its files still count once.
                "antigravity-cli": [conversations[0]]
            }
        }))
        .unwrap();
        let result = scan_all_clients_with_scanner_settings(
            home.to_str().unwrap(),
            &["antigravity-cli".to_string()],
            true,
            &settings,
        );
        assert_eq!(result.get(ClientId::AntigravityCli).len(), 2);

        let codex_only = HashSet::from([ClientId::Codex]);
        assert!(
            built_in_extra_scan_paths_for(home.to_str().unwrap(), &codex_only, true)
                .iter()
                .all(|(client, _)| *client != ClientId::AntigravityCli)
        );
    }

    #[test]
    #[serial]
    fn test_scan_all_clients_with_scanner_settings_dedups_settings_and_env_extra_paths() {
        let mut env =
            EnvGuard::capture(&["TOKSCALE_EXTRA_DIRS", "TOKSCALE_HEADLESS_DIR", "CODEX_HOME"]);
        env.remove("TOKSCALE_HEADLESS_DIR");
        let dir = TempDir::new().unwrap();
        let home = dir.path();
        env.set("CODEX_HOME", home.join(".codex"));

        let default_root = home.join(".codex/sessions");
        fs::create_dir_all(&default_root).unwrap();
        File::create(default_root.join("default.jsonl")).unwrap();

        let extra_root = home.join("workspace/project-a/.codex/sessions");
        fs::create_dir_all(&extra_root).unwrap();
        File::create(extra_root.join("extra.jsonl")).unwrap();

        env.set(
            "TOKSCALE_EXTRA_DIRS",
            format!("codex:{}", extra_root.join("..").join("sessions").display()),
        );

        let settings: ScannerSettings = serde_json::from_value(serde_json::json!({
            "extraScanPaths": {
                "codex": [extra_root]
            }
        }))
        .unwrap();

        let result = scan_all_clients_with_scanner_settings(
            home.to_str().unwrap(),
            &["codex".to_string()],
            true,
            &settings,
        );

        assert_eq!(result.get(ClientId::Codex).len(), 2);
    }

    #[test]
    #[serial]
    fn test_scan_all_clients_with_scanner_settings_respects_opencode_client_filter() {
        // Regression guard: previously the scanner unconditionally
        // merged `scanner.opencodeDbPaths` after the inner scan, which
        // bypassed the existing `enabled.contains(&ClientId::OpenCode)`
        // guard. A request like `tokscale --claude` would still pull in
        // user-pinned OpenCode dbs and inflate `parse_local_clients`
        // counts plus waste SQLite parsing work.
        //
        // The fix moves the merge inside the OpenCode-enabled block, so
        // this test exercises the four canonical filter shapes:
        //   1. ["claude"]    → opencode_dbs must be empty
        //   2. ["opencode"]  → both auto + user-configured dbs present
        //   3. ["synthetic"] → both present (synthetic enables all)
        //   4. []            → both present (empty filter = all clients)
        let dir = TempDir::new().unwrap();
        let home = dir.path();

        // Auto-discoverable channel db inside XDG data dir.
        let data_dir = home.join(".local/share/opencode");
        fs::create_dir_all(&data_dir).unwrap();
        let auto_db = data_dir.join("opencode.db");
        File::create(&auto_db).unwrap();

        // User-configured db living outside XDG_DATA_HOME (mirrors the
        // `OPENCODE_DB=/abs/path/opencode.db` use case).
        let outside_dir = home.join("elsewhere");
        fs::create_dir_all(&outside_dir).unwrap();
        let outside_db = outside_dir.join("opencode.db");
        File::create(&outside_db).unwrap();

        let settings = ScannerSettings {
            opencode_db_paths: vec![outside_db.clone()],
            ..Default::default()
        };

        let scan = |clients: &[&str]| {
            let owned: Vec<String> = clients.iter().map(|s| s.to_string()).collect();
            scan_all_clients_with_scanner_settings(home.to_str().unwrap(), &owned, false, &settings)
        };

        // 1. clients=["claude"] — OpenCode disabled, dbs must stay empty.
        let claude_only = scan(&["claude"]);
        assert!(
            claude_only.opencode_dbs.is_empty(),
            "scanner.opencodeDbPaths must NOT leak into a Claude-only scan, \
             got {:?}",
            claude_only.opencode_dbs
        );

        // 2. clients=["opencode"] — both auto-discovered + user-configured.
        let opencode_only = scan(&["opencode"]);
        assert!(
            opencode_only.opencode_dbs.iter().any(|p| p == &auto_db),
            "expected auto-discovered {} in {:?}",
            auto_db.display(),
            opencode_only.opencode_dbs
        );
        assert!(
            opencode_only.opencode_dbs.iter().any(|p| p == &outside_db),
            "expected user-configured {} in {:?}",
            outside_db.display(),
            opencode_only.opencode_dbs
        );

        // 3. clients=["synthetic"] — synthetic enables all clients, so
        //    both dbs must be present.
        let synthetic_only = scan(&["synthetic"]);
        assert!(
            synthetic_only.opencode_dbs.iter().any(|p| p == &auto_db),
            "synthetic-only filter must enable OpenCode auto-discovery, got {:?}",
            synthetic_only.opencode_dbs
        );
        assert!(
            synthetic_only.opencode_dbs.iter().any(|p| p == &outside_db),
            "synthetic-only filter must merge user-configured paths, got {:?}",
            synthetic_only.opencode_dbs
        );

        // 4. clients=[] — empty filter = all clients = both dbs present.
        let all_clients = scan(&[]);
        assert!(
            all_clients.opencode_dbs.iter().any(|p| p == &auto_db),
            "empty client filter must enable OpenCode auto-discovery, got {:?}",
            all_clients.opencode_dbs
        );
        assert!(
            all_clients.opencode_dbs.iter().any(|p| p == &outside_db),
            "empty client filter must merge user-configured paths, got {:?}",
            all_clients.opencode_dbs
        );
    }

    #[test]
    #[serial]
    fn test_scan_all_clients_opencode_picks_up_channel_suffixed_dbs() {
        let previous_xdg = std::env::var("XDG_DATA_HOME").ok();

        let dir = TempDir::new().unwrap();
        let home = dir.path();
        let data_dir = home.join(".local/share/opencode");
        fs::create_dir_all(&data_dir).unwrap();

        File::create(data_dir.join("opencode.db")).unwrap();
        File::create(data_dir.join("opencode-stable.db")).unwrap();
        File::create(data_dir.join("opencode-nightly.db")).unwrap();
        // Sidecars that must be ignored.
        File::create(data_dir.join("opencode.db-wal")).unwrap();
        File::create(data_dir.join("opencode-stable.db-shm")).unwrap();

        unsafe { std::env::set_var("XDG_DATA_HOME", home.join(".local/share")) };

        let result = scan_without_extra_dirs(home.to_str().unwrap(), &["opencode".to_string()]);

        let names: Vec<String> = result
            .opencode_dbs
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            names,
            vec![
                "opencode-nightly.db".to_string(),
                "opencode-stable.db".to_string(),
                "opencode.db".to_string(),
            ],
            "expected all channel dbs, got {names:?}"
        );

        restore_env("XDG_DATA_HOME", previous_xdg);
    }

    #[test]
    fn test_scan_all_clients_pi() {
        let dir = TempDir::new().unwrap();
        let home = dir.path();
        setup_mock_pi_dir(home);

        let result =
            scan_all_clients_with_env_strategy(home.to_str().unwrap(), &["pi".to_string()], false);
        assert_eq!(result.get(ClientId::Pi).len(), 1);
        assert!(result.get(ClientId::OpenCode).is_empty());
        assert!(result.get(ClientId::Claude).is_empty());
    }

    #[test]
    fn test_scan_all_clients_prime_agent_includes_root_and_rlm_child_sessions() {
        let dir = TempDir::new().unwrap();
        let home = dir.path();
        let root_dir = home.join(".prime/agent/sessions");
        let child_dir = home.join(".prime/agent/session-artifacts/root/sub-deadbeef");
        fs::create_dir_all(&root_dir).unwrap();
        fs::create_dir_all(&child_dir).unwrap();
        File::create(root_dir.join("root.jsonl")).unwrap();
        File::create(child_dir.join("child.jsonl")).unwrap();
        File::create(home.join(".prime/agent/session-artifacts/root/rlm-subagents.jsonl")).unwrap();

        let result = scan_all_clients_with_env_strategy(
            home.to_str().unwrap(),
            &["prime-agent".to_string()],
            false,
        );

        assert_eq!(result.get(ClientId::PrimeAgent).len(), 2);
        assert!(result
            .get(ClientId::PrimeAgent)
            .iter()
            .any(|path| path.ends_with("root.jsonl")));
        assert!(result
            .get(ClientId::PrimeAgent)
            .iter()
            .any(|path| path.ends_with("child.jsonl")));
        assert!(result.get(ClientId::Pi).is_empty());
    }

    #[test]
    #[serial]
    fn test_scan_all_clients_prime_agent_honors_session_dir_override() {
        let dir = TempDir::new().unwrap();
        let home = dir.path();
        let custom_root = home.join("custom/sessions");
        let child_dir = home.join("custom/session-artifacts/root/sub-deadbeef");
        fs::create_dir_all(&custom_root).unwrap();
        fs::create_dir_all(&child_dir).unwrap();
        File::create(custom_root.join("root.jsonl")).unwrap();
        File::create(child_dir.join("child.jsonl")).unwrap();

        let mut env = EnvGuard::capture(&[
            "PRIME_AGENT_SESSION_DIR",
            "PRIME_AGENT_CODING_AGENT_SESSION_DIR",
            "PRIME_AGENT_CODING_AGENT_DIR",
        ]);
        env.set("PRIME_AGENT_SESSION_DIR", "~/custom/sessions");
        env.remove("PRIME_AGENT_CODING_AGENT_SESSION_DIR");
        env.set(
            "PRIME_AGENT_CODING_AGENT_DIR",
            home.join("unused-agent-dir"),
        );
        let result = scan_all_clients_with_env_strategy(
            home.to_str().unwrap(),
            &["prime-agent".to_string()],
            true,
        );

        assert_eq!(result.get(ClientId::PrimeAgent).len(), 2);
        assert!(result
            .get(ClientId::PrimeAgent)
            .iter()
            .all(|path| path.starts_with(home.join("custom"))));
    }

    #[test]
    #[serial]
    fn test_prime_agent_roots_honor_agent_dir_and_legacy_session_override() {
        let dir = TempDir::new().unwrap();
        let home = dir.path();
        let mut env = EnvGuard::capture(&[
            "PRIME_AGENT_SESSION_DIR",
            "PRIME_AGENT_CODING_AGENT_SESSION_DIR",
            "PRIME_AGENT_CODING_AGENT_DIR",
        ]);
        env.remove("PRIME_AGENT_SESSION_DIR");
        env.remove("PRIME_AGENT_CODING_AGENT_SESSION_DIR");
        env.set("PRIME_AGENT_CODING_AGENT_DIR", "~/custom-agent");

        let roots = prime_agent_session_roots_with_env_strategy(home.to_str().unwrap(), true);
        assert_eq!(roots[0], home.join("custom-agent/sessions"));
        assert_eq!(roots[1], home.join("custom-agent/session-artifacts"));

        let legacy_sessions = home.join("legacy/sessions");
        env.set("PRIME_AGENT_CODING_AGENT_SESSION_DIR", &legacy_sessions);
        let roots = prime_agent_session_roots_with_env_strategy(home.to_str().unwrap(), true);
        assert_eq!(roots[0], legacy_sessions);
        assert_eq!(roots[1], home.join("legacy/session-artifacts"));

        // Match Prime Agent's `primary ?? legacy` environment lookup exactly:
        // an explicitly empty primary value suppresses the legacy variable,
        // then falls through to settings/default resolution.
        env.set("PRIME_AGENT_SESSION_DIR", "");
        let roots = prime_agent_session_roots_with_env_strategy(home.to_str().unwrap(), true);
        assert_eq!(roots[0], home.join("custom-agent/sessions"));
        assert_eq!(roots[1], home.join("custom-agent/session-artifacts"));
    }

    #[test]
    fn test_prime_agent_tilde_expansion_matches_upstream_forward_slash_only() {
        let home = if cfg!(windows) {
            r"C:\Users\test"
        } else {
            "/tmp/home"
        };
        assert_eq!(
            expand_tilde_path_with_home("~/sessions", home),
            PathBuf::from(home).join("sessions")
        );
        assert_eq!(
            expand_tilde_path_with_home(r"~\sessions", home),
            PathBuf::from(r"~\sessions")
        );
    }

    #[test]
    fn test_prime_agent_project_null_session_dir_resets_global_setting() {
        let dir = TempDir::new().unwrap();
        let home = dir.path();
        let global = home.join("global-settings.json");
        let project = home.join("project-settings.json");
        fs::write(&global, r#"{"sessionDir":"~/global-sessions"}"#).unwrap();
        fs::write(&project, r#"{"sessionDir":null}"#).unwrap();

        let setting = prime_agent_session_dir_from_settings_files(
            &global,
            Some(&project),
            home.to_str().unwrap(),
            Some(home),
        );
        assert_eq!(setting, Some(PrimeSessionDirSetting::Default));
        let sessions = match setting {
            Some(PrimeSessionDirSetting::Path(path))
            | Some(PrimeSessionDirSetting::CurrentDirectory(path)) => path,
            Some(PrimeSessionDirSetting::Default) | None => home.join("custom-agent/sessions"),
        };
        assert_eq!(sessions, home.join("custom-agent/sessions"));
    }

    #[test]
    fn test_prime_agent_empty_project_session_dir_resolves_to_current_directory() {
        let dir = TempDir::new().unwrap();
        let home = dir.path();
        let current_dir = home.join("project");
        let global = home.join("global-settings.json");
        let project = home.join("project-settings.json");
        fs::write(&global, r#"{"sessionDir":"~/global-sessions"}"#).unwrap();
        fs::write(&project, r#"{"sessionDir":""}"#).unwrap();

        let setting = prime_agent_session_dir_from_settings_files(
            &global,
            Some(&project),
            home.to_str().unwrap(),
            Some(&current_dir),
        );
        assert_eq!(
            setting,
            Some(PrimeSessionDirSetting::CurrentDirectory(current_dir))
        );
    }

    #[test]
    #[serial]
    fn test_prime_agent_empty_session_dir_scans_cwd_root_and_artifacts() {
        let dir = TempDir::new().unwrap();
        let home = dir.path();
        let project = home.join("work/project");
        fs::create_dir_all(project.join(".prime/agent")).unwrap();
        fs::write(
            project.join(".prime/agent/settings.json"),
            r#"{"sessionDir":""}"#,
        )
        .unwrap();
        let root = project.join("root.jsonl");
        let child = project.join("session-artifacts/root/sub-child/child.jsonl");
        fs::create_dir_all(child.parent().unwrap()).unwrap();
        fs::write(
            &root, "{}
",
        )
        .unwrap();
        fs::write(
            &child, "{}
",
        )
        .unwrap();
        fs::write(
            project.join("session-artifacts/root/rlm-subagents.jsonl"),
            "{}
",
        )
        .unwrap();

        let mut env = EnvGuard::capture(&[
            "PRIME_AGENT_SESSION_DIR",
            "PRIME_AGENT_CODING_AGENT_SESSION_DIR",
            "PRIME_AGENT_CODING_AGENT_DIR",
        ]);
        env.remove("PRIME_AGENT_SESSION_DIR");
        env.remove("PRIME_AGENT_CODING_AGENT_SESSION_DIR");
        env.remove("PRIME_AGENT_CODING_AGENT_DIR");
        let _current_dir = CurrentDirGuard::set(&project);
        let roots = prime_agent_session_roots_with_env_strategy(home.to_str().unwrap(), true);
        let result = scan_all_clients(home.to_str().unwrap(), &["prime-agent".to_string()]);

        let canonical_project = project.canonicalize().unwrap();
        assert_eq!(roots[0].canonicalize().unwrap(), canonical_project);
        assert_eq!(
            roots[1].canonicalize().unwrap(),
            project.join("session-artifacts").canonicalize().unwrap()
        );
        let files = result.get(ClientId::PrimeAgent);
        assert_eq!(files.len(), 2);
        let canonical_files: Vec<PathBuf> = files
            .iter()
            .map(|path| path.canonicalize().unwrap())
            .collect();
        assert!(canonical_files.contains(&root.canonicalize().unwrap()));
        assert!(canonical_files.contains(&child.canonicalize().unwrap()));
    }

    #[test]
    #[serial]
    fn test_prime_agent_roots_honor_settings_session_dir() {
        let dir = TempDir::new().unwrap();
        let home = dir.path();
        let agent_dir = home.join("custom-agent");
        fs::create_dir_all(&agent_dir).unwrap();
        fs::write(
            agent_dir.join("settings.json"),
            r#"{"sessionDir":"~/settings-sessions"}"#,
        )
        .unwrap();

        let mut env = EnvGuard::capture(&[
            "PRIME_AGENT_SESSION_DIR",
            "PRIME_AGENT_CODING_AGENT_SESSION_DIR",
            "PRIME_AGENT_CODING_AGENT_DIR",
        ]);
        env.remove("PRIME_AGENT_SESSION_DIR");
        env.remove("PRIME_AGENT_CODING_AGENT_SESSION_DIR");
        env.set("PRIME_AGENT_CODING_AGENT_DIR", &agent_dir);

        let roots = prime_agent_session_roots_with_env_strategy(home.to_str().unwrap(), true);
        assert_eq!(roots[0], home.join("settings-sessions"));
        assert_eq!(roots[1], home.join("session-artifacts"));
    }

    #[test]
    fn test_scan_all_clients_kimchi() {
        let dir = TempDir::new().unwrap();
        let home = dir.path();
        setup_mock_kimchi_dir(home);

        let result = scan_all_clients_with_env_strategy(
            home.to_str().unwrap(),
            &["kimchi".to_string()],
            false,
        );
        assert_eq!(result.get(ClientId::Kimchi).len(), 1);
        assert!(result.get(ClientId::Kimchi)[0]
            .to_string_lossy()
            .ends_with(".jsonl"));
        assert!(result.get(ClientId::Pi).is_empty());
    }

    #[test]
    #[serial]
    fn test_scan_all_clients_senpi() {
        let _env = senpi_test_env_guard();
        let dir = TempDir::new().unwrap();
        let home = dir.path();
        setup_mock_senpi_dir(home);

        let result = scan_all_clients_with_env_strategy(
            home.to_str().unwrap(),
            &["senpi".to_string()],
            false,
        );
        assert_eq!(result.get(ClientId::Senpi).len(), 1);
        assert!(result.get(ClientId::Senpi)[0]
            .ends_with("2026-07-29T15-19-53-436Z_019fae75-f35c-7b20-8d6f-e6dea8f7d9f5.jsonl"));
        assert!(result.get(ClientId::Pi).is_empty());
    }

    #[test]
    fn test_scan_all_clients_senpi_is_not_scanned_as_pi() {
        let dir = TempDir::new().unwrap();
        let home = dir.path();
        setup_mock_senpi_dir(home);

        let result =
            scan_all_clients_with_env_strategy(home.to_str().unwrap(), &["pi".to_string()], false);
        assert!(result.get(ClientId::Pi).is_empty());
        assert!(result.get(ClientId::Senpi).is_empty());
    }

    #[test]
    fn test_scan_all_clients_omp_scanned_as_omp() {
        let dir = TempDir::new().unwrap();
        let home = dir.path();
        setup_mock_omp_dir(home);

        let result =
            scan_all_clients_with_env_strategy(home.to_str().unwrap(), &["omp".to_string()], false);
        assert_eq!(result.get(ClientId::Omp).len(), 1);
        assert!(result.get(ClientId::Omp)[0].ends_with("2026-04-06T03-04-28Z_omp_ses_001.jsonl"));
        assert!(result.get(ClientId::Pi).is_empty());
        assert!(result.get(ClientId::OpenCode).is_empty());
    }

    #[test]
    fn test_scan_all_clients_omp_not_scanned_as_pi() {
        let dir = TempDir::new().unwrap();
        let home = dir.path();
        setup_mock_pi_dir(home);
        setup_mock_omp_dir(home);

        let result =
            scan_all_clients_with_env_strategy(home.to_str().unwrap(), &["pi".to_string()], false);
        assert_eq!(result.get(ClientId::Pi).len(), 1);
        assert!(result.get(ClientId::Pi)[0].ends_with("1733011200000_pi_ses_001.jsonl"));
        assert!(result.get(ClientId::Omp).is_empty());
    }

    #[test]
    fn test_scan_all_clients_pi_and_omp_each_scan_only_their_own_root() {
        let dir = TempDir::new().unwrap();
        let home = dir.path();
        setup_mock_pi_dir(home);
        setup_mock_omp_dir(home);

        let result = scan_all_clients_with_env_strategy(
            home.to_str().unwrap(),
            &["pi".to_string(), "omp".to_string()],
            false,
        );
        assert_eq!(result.get(ClientId::Pi).len(), 1);
        assert!(result.get(ClientId::Pi)[0].ends_with("1733011200000_pi_ses_001.jsonl"));
        assert_eq!(result.get(ClientId::Omp).len(), 1);
        assert!(result.get(ClientId::Omp)[0].ends_with("2026-04-06T03-04-28Z_omp_ses_001.jsonl"));
    }

    #[test]
    #[serial]
    fn test_scan_all_clients_zed_xdg_db() {
        let previous_xdg = std::env::var("XDG_DATA_HOME").ok();

        let dir = TempDir::new().unwrap();
        let home = dir.path();
        let zed_db = setup_mock_zed_xdg_db(home);
        unsafe { std::env::set_var("XDG_DATA_HOME", home.join(".local/share")) };

        let result = scan_without_extra_dirs(home.to_str().unwrap(), &["zed".to_string()]);

        assert_eq!(result.zed_db.as_ref(), Some(&zed_db));
        restore_env("XDG_DATA_HOME", previous_xdg);
    }

    #[cfg(target_os = "macos")]
    #[test]
    #[serial]
    fn test_scan_all_clients_zed_macos_fallback() {
        let previous_xdg = std::env::var("XDG_DATA_HOME").ok();

        let dir = TempDir::new().unwrap();
        let home = dir.path();
        let zed_db = setup_mock_zed_macos_db(home);
        unsafe { std::env::remove_var("XDG_DATA_HOME") };

        let result = scan_without_extra_dirs(home.to_str().unwrap(), &["zed".to_string()]);

        assert_eq!(result.zed_db.as_ref(), Some(&zed_db));
        restore_env("XDG_DATA_HOME", previous_xdg);
    }

    #[test]
    fn test_scan_all_clients_claude() {
        let dir = TempDir::new().unwrap();
        let home = dir.path();
        setup_mock_claude_dir(home);

        let result = scan_all_clients_with_env_strategy(
            home.to_str().unwrap(),
            &["claude".to_string()],
            false,
        );
        assert_eq!(result.get(ClientId::Claude).len(), 1);
        assert!(result.get(ClientId::OpenCode).is_empty());
    }

    /// Regression for #815: nested-layout subagent/workflow transcripts
    /// (`<session>/subagents/workflows/<wf>/agent-*.jsonl`) must be discovered by
    /// the recursive project-dir walk, so their usage is counted. The sibling
    /// `journal.jsonl` orchestration metadata is discovered too, but the parser
    /// drops it (covered in the claudecode parser tests).
    #[test]
    fn test_scan_all_clients_claude_nested_workflow_agents() {
        let dir = TempDir::new().unwrap();
        let home = dir.path();
        let wf = home.join(".claude/projects/myproject/sess-uuid/subagents/workflows/wf_abc");
        fs::create_dir_all(&wf).unwrap();
        let agent = wf.join("agent-a123.jsonl");
        File::create(&agent).unwrap().write_all(b"{}\n").unwrap();
        File::create(wf.join("journal.jsonl"))
            .unwrap()
            .write_all(b"{}\n")
            .unwrap();

        let result = scan_all_clients_with_env_strategy(
            home.to_str().unwrap(),
            &["claude".to_string()],
            false,
        );
        assert!(
            result.get(ClientId::Claude).iter().any(|p| p == &agent),
            "nested workflow agent transcript must be discovered, got {:?}",
            result.get(ClientId::Claude)
        );
    }

    #[test]
    fn test_scan_all_clients_claude_transcripts() {
        let dir = TempDir::new().unwrap();
        let home = dir.path();
        setup_mock_claude_dir(home);
        let transcript = setup_mock_claude_transcripts_dir(home);

        let result = scan_all_clients_with_env_strategy(
            home.to_str().unwrap(),
            &["claude".to_string()],
            false,
        );

        assert_eq!(result.get(ClientId::Claude).len(), 2);
        assert!(
            result
                .get(ClientId::Claude)
                .iter()
                .any(|path| path == &transcript),
            "expected Claude transcript {} in {:?}",
            transcript.display(),
            result.get(ClientId::Claude)
        );
        assert!(result.get(ClientId::OpenCode).is_empty());
    }

    #[test]
    fn test_scan_all_clients_claude_transcripts_without_projects_dir() {
        let dir = TempDir::new().unwrap();
        let home = dir.path();
        let transcript = setup_mock_claude_transcripts_dir(home);

        let result = scan_all_clients_with_env_strategy(
            home.to_str().unwrap(),
            &["claude".to_string()],
            false,
        );

        assert_eq!(result.get(ClientId::Claude), &vec![transcript]);
        assert!(result.get(ClientId::OpenCode).is_empty());
    }

    #[test]
    #[serial]
    fn test_scan_all_clients_claude_honors_claude_config_dir() {
        let mut env = EnvGuard::capture(&["CLAUDE_CONFIG_DIR"]);

        let dir = TempDir::new().unwrap();
        let home = dir.path();
        // A stray ~/.claude/projects entry must be ignored once
        // CLAUDE_CONFIG_DIR redirects the client elsewhere.
        setup_mock_claude_dir(home);

        let custom_root = home.join("custom-claude-config");
        let custom_projects = custom_root.join("projects").join("myproject");
        fs::create_dir_all(&custom_projects).unwrap();
        let custom_conversation = custom_projects.join("conversation.jsonl");
        File::create(&custom_conversation)
            .unwrap()
            .write_all(b"")
            .unwrap();
        let custom_transcripts = custom_root.join("transcripts");
        fs::create_dir_all(&custom_transcripts).unwrap();
        let custom_transcript = custom_transcripts.join("ses_123456789012345678901234567.jsonl");
        File::create(&custom_transcript)
            .unwrap()
            .write_all(b"")
            .unwrap();

        env.set("CLAUDE_CONFIG_DIR", custom_root);

        let result = scan_all_clients_with_env_strategy(
            home.to_str().unwrap(),
            &["claude".to_string()],
            true,
        );

        assert_eq!(result.get(ClientId::Claude).len(), 2);
        assert!(
            result
                .get(ClientId::Claude)
                .iter()
                .any(|p| p == &custom_conversation),
            "expected {} in {:?}",
            custom_conversation.display(),
            result.get(ClientId::Claude)
        );
        assert!(
            result
                .get(ClientId::Claude)
                .iter()
                .any(|p| p == &custom_transcript),
            "expected {} in {:?}",
            custom_transcript.display(),
            result.get(ClientId::Claude)
        );
    }

    #[test]
    fn test_scan_all_clients_claude_discovers_cc_mirror_variant_projects() {
        let dir = TempDir::new().unwrap();
        let home = dir.path();
        setup_mock_claude_dir(home);

        let variant_dir = home.join(".cc-mirror/kimi-code");
        let config_dir = variant_dir.join("config");
        let project_dir = config_dir.join("projects/project-one");
        fs::create_dir_all(&project_dir).unwrap();
        let variant_file = variant_dir.join("variant.json");
        fs::write(
            &variant_file,
            format!(
                r#"{{"name":"kimi-code","provider":"kimi","configDir":{}}}"#,
                json_path_literal(&config_dir)
            ),
        )
        .unwrap();
        let variant_session = project_dir.join("variant-session.jsonl");
        File::create(&variant_session).unwrap();

        let result = scan_all_clients_with_env_strategy(
            home.to_str().unwrap(),
            &["claude".to_string()],
            false,
        );

        assert_eq!(result.get(ClientId::Claude).len(), 2);
        assert!(
            result
                .get(ClientId::Claude)
                .iter()
                .any(|path| path == &variant_session),
            "expected cc-mirror session {} in {:?}",
            variant_session.display(),
            result.get(ClientId::Claude)
        );
    }

    #[test]
    fn test_scan_all_clients_claude_dedups_cc_mirror_config_dir_pointing_at_normal_claude() {
        let dir = TempDir::new().unwrap();
        let home = dir.path();
        setup_mock_claude_dir(home);

        let normal_claude_dir = home.join(".claude");
        let variant_dir = home.join(".cc-mirror/plain-mirror");
        fs::create_dir_all(&variant_dir).unwrap();
        fs::write(
            variant_dir.join("variant.json"),
            format!(
                r#"{{"name":"plain-mirror","provider":"mirror","configDir":{}}}"#,
                json_path_literal(&normal_claude_dir)
            ),
        )
        .unwrap();

        let result = scan_all_clients_with_env_strategy(
            home.to_str().unwrap(),
            &["claude".to_string()],
            false,
        );

        assert_eq!(
            result.get(ClientId::Claude).len(),
            1,
            "cc-mirror variants pointing at ~/.claude must not duplicate normal Claude files"
        );
    }

    #[test]
    fn test_scan_all_clients_gemini() {
        let dir = TempDir::new().unwrap();
        let home = dir.path();
        setup_mock_gemini_dir(home);

        let result = scan_all_clients_with_env_strategy(
            home.to_str().unwrap(),
            &["gemini".to_string()],
            false,
        );
        assert_eq!(result.get(ClientId::Gemini).len(), 1);
        assert!(result.get(ClientId::OpenCode).is_empty());
    }

    #[test]
    fn test_scan_all_clients_gemini_jsonl_session() {
        let dir = TempDir::new().unwrap();
        let home = dir.path();
        let gemini_path = home.join(".gemini/tmp/123/chats");
        fs::create_dir_all(&gemini_path).unwrap();
        File::create(gemini_path.join("session-abc.jsonl")).unwrap();

        let result = scan_all_clients_with_env_strategy(
            home.to_str().unwrap(),
            &["gemini".to_string()],
            false,
        );
        assert_eq!(result.get(ClientId::Gemini).len(), 1);
        assert!(result.get(ClientId::Gemini)[0].ends_with("session-abc.jsonl"));
    }

    #[test]
    fn test_scan_all_clients_copilot() {
        let dir = TempDir::new().unwrap();
        let home = dir.path();
        setup_mock_copilot_dir(home);

        let result = scan_all_clients_with_env_strategy(
            home.to_str().unwrap(),
            &["copilot".to_string()],
            false,
        );

        assert_eq!(result.get(ClientId::Copilot).len(), 1);
        assert!(result.get(ClientId::Copilot)[0].ends_with("copilot.jsonl"));
        assert!(result.copilot_session_store_db.is_none());
    }

    #[test]
    fn test_scan_all_clients_copilot_discovers_empty_window_sessions() {
        let dir = TempDir::new().unwrap();
        let home = dir.path();
        let empty_window_dir =
            home.join("AppData/Roaming/Code/User/globalStorage/emptyWindowChatSessions");
        fs::create_dir_all(&empty_window_dir).unwrap();
        let session = empty_window_dir.join("eeeeeeee-0000-0000-0000-000000000000.jsonl");
        File::create(&session).unwrap();

        let result = scan_all_clients_with_env_strategy(
            home.to_str().unwrap(),
            &["copilot".to_string()],
            false,
        );

        assert_eq!(result.copilot_vscode_sessions, vec![session.clone()]);
        assert_eq!(result.get(ClientId::Copilot).len(), 0);
    }

    #[test]
    fn test_scan_all_clients_copilot_discovers_session_store_db() {
        let dir = TempDir::new().unwrap();
        let home = dir.path();
        let copilot_dir = home.join(".copilot");
        fs::create_dir_all(&copilot_dir).unwrap();
        let session_store_db = copilot_dir.join("session-store.db");
        File::create(&session_store_db).unwrap();

        let result = scan_all_clients_with_env_strategy(
            home.to_str().unwrap(),
            &["copilot".to_string()],
            false,
        );

        assert_eq!(
            result.copilot_session_store_db.as_ref(),
            Some(&session_store_db)
        );
        assert!(result.copilot_desktop_db.is_none());
    }

    #[test]
    fn test_scan_all_clients_copilot_discovers_session_state_files() {
        let dir = TempDir::new().unwrap();
        let home = dir.path();
        let session_state_dir = home.join(".copilot/session-state/test-session-1");
        fs::create_dir_all(&session_state_dir).unwrap();
        let events_file = session_state_dir.join("events.jsonl");
        File::create(&events_file).unwrap();

        let result = scan_all_clients_with_env_strategy(
            home.to_str().unwrap(),
            &["copilot".to_string()],
            false,
        );

        assert_eq!(result.copilot_session_state_files, vec![events_file]);
    }

    #[test]
    #[serial]
    fn test_scan_all_clients_copilot_includes_explicit_exporter_file() {
        let previous = std::env::var("COPILOT_OTEL_FILE_EXPORTER_PATH").ok();

        let dir = TempDir::new().unwrap();
        let home = dir.path();
        let explicit_dir = home.join("otel-export");
        fs::create_dir_all(&explicit_dir).unwrap();
        let explicit_file = explicit_dir.join("copilot-explicit.jsonl");
        File::create(&explicit_file).unwrap();

        unsafe { std::env::set_var("COPILOT_OTEL_FILE_EXPORTER_PATH", &explicit_file) };

        let result = scan_without_extra_dirs(home.to_str().unwrap(), &["copilot".to_string()]);

        assert_eq!(result.get(ClientId::Copilot), &vec![explicit_file]);

        restore_env("COPILOT_OTEL_FILE_EXPORTER_PATH", previous);
    }

    #[test]
    fn test_scan_all_clients_openclaw_jsonl_only() {
        let dir = TempDir::new().unwrap();
        let home = dir.path();
        setup_mock_openclaw_dir(home);

        let result = scan_all_clients_with_env_strategy(
            home.to_str().unwrap(),
            &["openclaw".to_string()],
            false,
        );
        assert_eq!(result.get(ClientId::OpenClaw).len(), 3);
        assert!(result
            .get(ClientId::OpenClaw)
            .iter()
            .any(|path| path.ends_with("session-abc.jsonl")));
        assert!(result
            .get(ClientId::OpenClaw)
            .iter()
            .any(|path| path.ends_with("session-deleted.jsonl.deleted.123")));
        assert!(result
            .get(ClientId::OpenClaw)
            .iter()
            .any(|path| path.ends_with("session-reset.jsonl.reset.456")));
    }

    /// Mirror the current OpenClaw layout beside the JSONL one:
    /// `~/.openclaw/agents/<agentId>/agent/openclaw-agent.sqlite`, with the
    /// sidecars and sentinels that live next to a real store.
    fn setup_mock_openclaw_sqlite_agents(base: &std::path::Path) -> Vec<PathBuf> {
        let agents = base.join(".openclaw/agents");
        let main_db = agents.join("main/agent/openclaw-agent.sqlite");
        let work_db = agents.join("work/agent/openclaw-agent.sqlite");
        for db in [&main_db, &work_db] {
            fs::create_dir_all(db.parent().unwrap()).unwrap();
            File::create(db).unwrap();
        }
        // WAL/SHM sidecars are read through the main file, and the incognito
        // basename is a process-held sentinel, never a store to parse.
        File::create(agents.join("main/agent/openclaw-agent.sqlite-wal")).unwrap();
        File::create(agents.join("main/agent/openclaw-agent.sqlite-shm")).unwrap();
        File::create(
            agents
                .join("main/agent")
                .join(crate::sessions::openclaw::OPENCLAW_INCOGNITO_AGENT_DB_FILENAME),
        )
        .unwrap();
        // A partial install (agent dir without a store), an agent with only
        // legacy sessions, and a stray file at the agents root.
        fs::create_dir_all(agents.join("empty/agent")).unwrap();
        fs::create_dir_all(agents.join("legacy-only/sessions")).unwrap();
        File::create(agents.join("README.txt")).unwrap();
        // The Codex home OpenClaw gives its Codex app-server harness, with a
        // rollout the openclaw lane reads and a history file it ignores.
        let codex_sessions = agents.join("main/agent/codex-home/sessions/2026/08/30");
        fs::create_dir_all(&codex_sessions).unwrap();
        File::create(
            codex_sessions
                .join("rollout-2026-08-30T10-00-00-0192f3a4-5b6c-7d8e-9f01-23456789abcd.jsonl"),
        )
        .unwrap();
        File::create(agents.join("main/agent/codex-home/history.jsonl")).unwrap();
        vec![main_db, work_db]
    }

    #[test]
    fn test_scan_all_clients_discovers_openclaw_agent_sqlite_databases() {
        let dir = TempDir::new().unwrap();
        let home = dir.path();
        setup_mock_openclaw_dir(home);
        let expected = setup_mock_openclaw_sqlite_agents(home);

        let result = scan_all_clients_with_env_strategy(
            home.to_str().unwrap(),
            &["openclaw".to_string()],
            false,
        );
        assert_eq!(result.openclaw_dbs, expected);
        // JSONL discovery is unchanged (the three transcripts plus the two
        // files under codex-home, which the lane classifies), and no SQLite
        // file leaks into it.
        assert_eq!(result.get(ClientId::OpenClaw).len(), 5);
        assert!(result
            .get(ClientId::OpenClaw)
            .iter()
            .all(|path| !path.to_string_lossy().contains("sqlite")));
        assert!(result
            .get(ClientId::OpenClaw)
            .iter()
            .any(|path| path.components().any(|c| c.as_os_str() == "codex-home")));
    }

    #[test]
    fn test_scan_all_clients_openclaw_sqlite_only_discovered_when_openclaw_enabled() {
        let dir = TempDir::new().unwrap();
        let home = dir.path();
        setup_mock_openclaw_sqlite_agents(home);

        let result = scan_all_clients_with_env_strategy(
            home.to_str().unwrap(),
            &["claude".to_string()],
            false,
        );
        assert!(result.openclaw_dbs.is_empty());
    }

    #[test]
    fn test_scan_all_clients_discovers_openclaw_sqlite_under_legacy_and_extra_roots() {
        let dir = TempDir::new().unwrap();
        let home = dir.path();
        let default_dbs = setup_mock_openclaw_sqlite_agents(home);

        let legacy_db = home.join(".moltbot/agents/main/agent/openclaw-agent.sqlite");
        fs::create_dir_all(legacy_db.parent().unwrap()).unwrap();
        File::create(&legacy_db).unwrap();

        let imported_root = home.join("imports/imac/openclaw/agents");
        let imported_db = imported_root.join("main/agent/openclaw-agent.sqlite");
        fs::create_dir_all(imported_db.parent().unwrap()).unwrap();
        File::create(&imported_db).unwrap();

        let mut settings = ScannerSettings::default();
        settings.extra_scan_paths.insert(
            "openclaw".to_string(),
            vec![
                imported_root.clone(),
                // Aliases the default root: must not present its stores twice.
                home.join(".openclaw/agents"),
            ],
        );

        let result = scan_all_clients_with_scanner_settings(
            home.to_str().unwrap(),
            &["openclaw".to_string()],
            false,
            &settings,
        );

        let mut expected = default_dbs;
        expected.push(legacy_db);
        expected.push(imported_db);
        expected.sort_unstable();
        assert_eq!(result.openclaw_dbs, expected);
    }

    #[test]
    fn test_discover_openclaw_agent_dbs_missing_root_is_empty() {
        let dir = TempDir::new().unwrap();
        assert!(discover_openclaw_agent_dbs(&dir.path().join("nope")).is_empty());
        // A file where the agents root should be is not an error either.
        let file_root = dir.path().join("agents");
        File::create(&file_root).unwrap();
        assert!(discover_openclaw_agent_dbs(&file_root).is_empty());
    }

    #[test]
    fn test_scan_all_clients_openclaw_transcript_copies() {
        let dir = TempDir::new().unwrap();
        let home = dir.path();
        setup_mock_openclaw_dir(home);
        setup_mock_openclaw_transcript_copies(home);

        let result = scan_all_clients_with_env_strategy(
            home.to_str().unwrap(),
            &["openclaw".to_string()],
            false,
        );
        let names: Vec<String> = result
            .get(ClientId::OpenClaw)
            .iter()
            .map(|path| path.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert!(names.iter().any(|n| n.ends_with(".bak")), "{names:?}");
        assert!(
            names.iter().any(|n| n.contains(".jsonl.broken-")),
            "{names:?}"
        );
        assert!(
            names
                .iter()
                .any(|n| n.contains(".pre-doctor-json-shape-repair-")),
            "a backup suffix mentioning json is still a transcript: {names:?}"
        );
        assert!(
            !names.iter().any(|n| n.contains(".codex-app-server.json")),
            "binding sidecars are JSON metadata, not transcripts: {names:?}"
        );
        assert_eq!(result.get(ClientId::OpenClaw).len(), 6);
    }

    #[test]
    fn test_scan_all_clients_openclaw_request_scans_codex_roots_as_lookup() {
        // OpenClaw can run Codex app-server against the user's own Codex home,
        // and the rollouts it leaves there are OpenClaw's usage. An
        // openclaw-only request therefore scans the Codex roots too; the
        // parse lanes keep only the OpenClaw-originated ones.
        let dir = TempDir::new().unwrap();
        let home = dir.path();
        setup_mock_openclaw_dir(home);
        let codex_sessions = home.join(".codex/sessions/2026/08/30");
        fs::create_dir_all(&codex_sessions).unwrap();
        File::create(
            codex_sessions
                .join("rollout-2026-08-30T10-00-00-0192f3a4-5b6c-7d8e-9f01-23456789abcd.jsonl"),
        )
        .unwrap();

        let openclaw_only = scan_all_clients_with_env_strategy(
            home.to_str().unwrap(),
            &["openclaw".to_string()],
            false,
        );
        assert_eq!(openclaw_only.get(ClientId::Codex).len(), 1);

        // Unrelated clients do not pull the Codex roots in.
        let claude_only = scan_all_clients_with_env_strategy(
            home.to_str().unwrap(),
            &["claude".to_string()],
            false,
        );
        assert!(claude_only.get(ClientId::Codex).is_empty());
    }

    #[test]
    #[serial]
    fn test_scan_all_clients_openclaw_codex_home_rollout_is_listed_under_openclaw_only() {
        // `CODEX_HOME` aimed at an agent's codex-home makes the Codex roots
        // overlap the OpenClaw agents tree. The rollout there is OpenClaw's by
        // location, and the scan lists it for openclaw alone; listing it for
        // codex as well would have each lane emit it under its own client.
        let dir = TempDir::new().unwrap();
        let home = dir.path();
        setup_mock_openclaw_dir(home);
        let codex_home = home.join(".openclaw/agents/main/agent/codex-home");
        let rollout = codex_home.join(
            "sessions/2026/08/30/rollout-2026-08-30T10-00-00-0192f3a4-5b6c-7d8e-9f01-23456789abcd.jsonl",
        );
        fs::create_dir_all(rollout.parent().unwrap()).unwrap();
        File::create(&rollout).unwrap();
        let mut env = EnvGuard::capture(&["CODEX_HOME"]);
        env.set("CODEX_HOME", &codex_home);

        let both = scan_without_extra_dirs(
            home.to_str().unwrap(),
            &["codex".to_string(), "openclaw".to_string()],
        );
        assert!(
            both.get(ClientId::Codex).is_empty(),
            "{:?}",
            both.get(ClientId::Codex)
        );
        assert!(both.get(ClientId::OpenClaw).contains(&rollout));

        // Without openclaw in the request the agents tree is never walked,
        // and the directory the user pointed Codex at is Codex's.
        let codex_only = scan_without_extra_dirs(home.to_str().unwrap(), &["codex".to_string()]);
        assert_eq!(codex_only.get(ClientId::Codex), &vec![rollout.clone()]);
    }

    #[test]
    fn test_scan_all_clients_openclaw_deleted_transcript() {
        let dir = TempDir::new().unwrap();
        let home = dir.path();

        let openclaw_sessions = home.join(".openclaw/agents/main/sessions");
        fs::create_dir_all(&openclaw_sessions).unwrap();
        File::create(openclaw_sessions.join("session-archived.jsonl.deleted.1700000000000"))
            .unwrap();

        let result = scan_all_clients_with_env_strategy(
            home.to_str().unwrap(),
            &["openclaw".to_string()],
            false,
        );
        assert_eq!(result.get(ClientId::OpenClaw).len(), 1);
        assert!(result.get(ClientId::OpenClaw)[0]
            .ends_with("session-archived.jsonl.deleted.1700000000000"));
    }

    #[test]
    fn scan_openclaw_excludes_only_canonical_compaction_checkpoints() {
        let dir = TempDir::new().unwrap();
        let sessions = dir.path().join(".openclaw/agents/main/sessions");
        fs::create_dir_all(&sessions).unwrap();
        let checkpoint = "11111111-1111-4111-8111-111111111111";

        let kept = [
            "primary.jsonl",
            "primary.checkpoint.not-a-uuid.jsonl",
            "primary.checkpoint.11111111-1111-0111-8111-111111111111.jsonl",
            "named-checkpoint-session.jsonl.deleted.legacy-timestamp",
            "primary.checkpoint.not-a-uuid.jsonl.reset.legacy-timestamp.zst",
        ];
        for name in kept {
            fs::write(sessions.join(name), b"{}").unwrap();
        }
        for name in [
            format!("primary.checkpoint.{checkpoint}.jsonl"),
            format!("primary.checkpoint.{checkpoint}.jsonl.zst"),
            format!("primary.checkpoint.{checkpoint}.jsonl.deleted.legacy-timestamp"),
            format!("primary.checkpoint.{checkpoint}.jsonl.reset.legacy-timestamp.zst"),
        ] {
            fs::write(sessions.join(name), b"{}").unwrap();
        }

        let scan = scan_all_clients_with_env_strategy(
            dir.path().to_str().unwrap(),
            &["openclaw".to_string()],
            false,
        );
        let names: HashSet<_> = scan
            .get(ClientId::OpenClaw)
            .iter()
            .filter_map(|path| path.file_name().and_then(|name| name.to_str()))
            .collect();
        assert_eq!(names, kept.into_iter().collect());

        let checkpoint_only = dir.path().join(".openclaw/agents/checkpoint-only/sessions");
        fs::create_dir_all(&checkpoint_only).unwrap();
        fs::write(
            checkpoint_only.join(format!("only.checkpoint.{checkpoint}.jsonl")),
            b"{}",
        )
        .unwrap();
        let scan = scan_directory(checkpoint_only.to_str().unwrap(), "*.jsonl*");
        assert!(
            scan.is_empty(),
            "checkpoint-only roots must contribute no sources"
        );
    }

    #[test]
    fn scan_openclaw_compressed_transcripts_reaches_the_parser() {
        let dir = TempDir::new().unwrap();
        let sessions = dir.path().join(".openclaw/agents/main/sessions");
        fs::create_dir_all(&sessions).unwrap();
        let content = br#"{"type":"message","message":{"role":"assistant","provider":"anthropic","model":"claude-sonnet-4-6","usage":{"input":100,"output":50},"timestamp":1788566869012}}"#;
        for name in [
            "plain-archive.jsonl.zst",
            "deleted.jsonl.deleted.timestamp.nonce.zst",
            "reset.jsonl.reset.timestamp.nonce.zst",
        ] {
            fs::write(
                sessions.join(name),
                zstd::encode_all(&content[..], 0).unwrap(),
            )
            .unwrap();
        }
        fs::write(sessions.join("unrelated.zst"), b"not a session").unwrap();

        let scan = scan_all_clients_with_env_strategy(
            dir.path().to_str().unwrap(),
            &["openclaw".to_string()],
            false,
        );
        assert_eq!(scan.get(ClientId::OpenClaw).len(), 3);
        for path in scan.get(ClientId::OpenClaw) {
            let messages = crate::sessions::openclaw::parse_openclaw_transcript(path);
            assert_eq!(messages.len(), 1);
            assert_eq!(messages[0].tokens.total(), 150);
        }
    }

    #[test]
    fn test_scan_all_clients_multiple() {
        let dir = TempDir::new().unwrap();
        let home = dir.path();

        setup_mock_claude_dir(home);
        setup_mock_gemini_dir(home);

        // use_env_roots=false to avoid interference from TOKSCALE_EXTRA_DIRS
        // set by parallel tests
        let result = scan_all_clients_with_env_strategy(
            home.to_str().unwrap(),
            &["claude".to_string(), "gemini".to_string()],
            false,
        );

        assert_eq!(result.get(ClientId::Claude).len(), 1);
        assert_eq!(result.get(ClientId::Gemini).len(), 1);
        assert!(result.get(ClientId::OpenCode).is_empty());
        assert!(result.get(ClientId::Codex).is_empty());
    }

    #[test]
    fn test_scan_all_clients_kiro_includes_cli_and_global_storage() {
        let dir = TempDir::new().unwrap();
        let home = dir.path();
        setup_mock_kiro_dir(home);
        setup_mock_kiro_global_storage_dir(home);

        let result = scan_all_clients_with_env_strategy(
            home.to_str().unwrap(),
            &["kiro".to_string()],
            false,
        );
        assert_eq!(result.get(ClientId::Kiro).len(), 4);
        assert!(result
            .get(ClientId::Kiro)
            .iter()
            .any(|p| p.ends_with("session-001.json")));
        assert!(result
            .get(ClientId::Kiro)
            .iter()
            .any(|p| p.ends_with("execution.chat")));
        assert!(result
            .get(ClientId::Kiro)
            .iter()
            .any(|p| p.ends_with("execution")));
    }

    #[test]
    fn test_scan_all_clients_kiro_includes_ide_sessions() {
        let dir = TempDir::new().unwrap();
        let home = dir.path();

        let sess_dir = home.join(".kiro/sessions/workspace-a/sess_02f1c107");
        fs::create_dir_all(&sess_dir).unwrap();
        File::create(sess_dir.join("session.json")).unwrap();
        File::create(sess_dir.join("messages.jsonl")).unwrap();

        let result = scan_all_clients_with_env_strategy(
            home.to_str().unwrap(),
            &["kiro".to_string()],
            false,
        );
        assert!(result
            .get(ClientId::Kiro)
            .iter()
            .any(|p| p.ends_with("sess_02f1c107/session.json")));
        // The sibling messages.jsonl is read by the parser, not scanned directly.
        assert!(!result
            .get(ClientId::Kiro)
            .iter()
            .any(|p| p.ends_with("messages.jsonl")));
    }

    /// The `workspace_key` a Crush fixture path should produce, spelled out
    /// here rather than obtained from the production normalizer.
    ///
    /// `scan_crush_registry` keys a workspace with `normalize_workspace_key`,
    /// which folds `\` to `/` on purpose so one workspace reached under two
    /// separator spellings is one key. That fold is the claim these tests
    /// carry on Windows, and a raw `display()` expectation could not state it —
    /// it only agreed with the normalizer on Unix, where there is nothing to
    /// fold.
    ///
    /// Calling `normalize_workspace_key` in the expectation states it, but
    /// states it self-referentially: production applies the same function to
    /// the same input, so the assertion would hold no matter what that function
    /// did, including nothing. The fold is one line to write out, so write it
    /// out — this expectation is wrong whenever the normalizer stops folding,
    /// which is the entire point of having it.
    ///
    /// The single `replace` is the whole rule for these inputs. The normalizer
    /// also collapses repeated separators and trims a trailing one; a
    /// `TempDir`-rooted `join` produces neither, so nothing else applies. (It
    /// agrees on a UNC root too: `\\srv\share\p` folds to `//srv/share/p` with
    /// no doubled separator left inside to collapse.)
    fn expected_workspace_key(path: &Path) -> Option<String> {
        Some(path.to_string_lossy().replace('\\', "/"))
    }

    #[test]
    fn test_scan_crush_registry_resolves_relative_and_absolute_data_dirs() {
        let dir = TempDir::new().unwrap();
        let project_a = dir.path().join("project-a");
        let project_b_data = dir.path().join("project-b-data");
        fs::create_dir_all(project_a.join(".crush")).unwrap();
        fs::create_dir_all(&project_b_data).unwrap();
        File::create(project_a.join(".crush").join("crush.db")).unwrap();
        File::create(project_b_data.join("crush.db")).unwrap();

        let registry_path = dir.path().join("projects.json");
        let projects_json = format!(
            r#"{{
  "projects": [
    {{ "path": {}, "data_dir": ".crush" }},
    {{ "path": {}, "data_dir": {} }},
    {{ "path": {}, "data_dir": ".crush" }}
  ]
}}"#,
            json_path_literal(&project_a),
            json_path_literal(&dir.path().join("project-b")),
            json_path_literal(&project_b_data),
            json_path_literal(&dir.path().join("missing-project")),
        );
        setup_mock_crush_registry(&registry_path, &projects_json);

        let result = scan_crush_registry(&registry_path);
        assert_eq!(
            result,
            vec![
                CrushDbSource {
                    db_path: project_a.join(".crush").join("crush.db"),
                    workspace_key: expected_workspace_key(&project_a),
                    workspace_label: Some("project-a".to_string()),
                },
                CrushDbSource {
                    db_path: project_b_data.join("crush.db"),
                    workspace_key: expected_workspace_key(&dir.path().join("project-b")),
                    workspace_label: Some("project-b".to_string()),
                },
            ]
        );
    }

    #[test]
    fn test_scan_crush_registry_skips_malformed_project_entries() {
        let dir = TempDir::new().unwrap();
        let valid_project = dir.path().join("valid-project");
        fs::create_dir_all(valid_project.join(".crush")).unwrap();
        File::create(valid_project.join(".crush").join("crush.db")).unwrap();

        let registry_path = dir.path().join("projects.json");
        let projects_json = format!(
            r#"{{
  "projects": [
    {{ "path": {}, "data_dir": ".crush" }},
    {{ "path": 123, "data_dir": ".crush" }},
    {{ "data_dir": ".crush" }},
    "not-an-object"
  ]
}}"#,
            json_path_literal(&valid_project)
        );
        setup_mock_crush_registry(&registry_path, &projects_json);

        let result = scan_crush_registry(&registry_path);
        assert_eq!(
            result,
            vec![CrushDbSource {
                db_path: valid_project.join(".crush").join("crush.db"),
                workspace_key: expected_workspace_key(&valid_project),
                workspace_label: Some("valid-project".to_string()),
            }]
        );
    }

    #[test]
    #[serial]
    fn test_discover_crush_dbs_ignores_cwd_without_override() {
        let previous_xdg = std::env::var("XDG_DATA_HOME").ok();
        let previous_dir = std::env::current_dir().unwrap();

        let dir = TempDir::new().unwrap();
        let home = dir.path().join("home");
        let project = dir.path().join("workspace");
        let nested = project.join("src/subdir");
        let xdg = dir.path().join("xdg");

        fs::create_dir_all(&nested).unwrap();
        fs::create_dir_all(xdg.join("crush")).unwrap();
        fs::create_dir_all(project.join(".crush")).unwrap();
        File::create(project.join(".crush").join("crush.db")).unwrap();
        fs::write(
            xdg.join("crush").join("projects.json"),
            r#"{"projects":[]}"#,
        )
        .unwrap();

        unsafe { std::env::set_var("XDG_DATA_HOME", &xdg) };
        std::env::set_current_dir(&nested).unwrap();

        let result = discover_crush_dbs(home.to_str().unwrap(), false);
        assert!(result.is_empty());

        restore_current_dir(&previous_dir);
        restore_env("XDG_DATA_HOME", previous_xdg);
    }

    #[test]
    #[serial]
    fn test_discover_crush_dbs_honors_crush_global_data_env() {
        let previous_global = std::env::var("CRUSH_GLOBAL_DATA").ok();
        let previous_xdg = std::env::var("XDG_DATA_HOME").ok();
        let previous_local_app_data = std::env::var("LOCALAPPDATA").ok();
        unsafe { std::env::remove_var("LOCALAPPDATA") };

        let dir = TempDir::new().unwrap();
        let home = dir.path().join("home");
        let global_data = dir.path().join("crush-global");
        let project = dir.path().join("project");
        fs::create_dir_all(project.join(".crush")).unwrap();
        File::create(project.join(".crush").join("crush.db")).unwrap();

        let projects_json = format!(
            r#"{{ "projects": [ {{ "path": {}, "data_dir": ".crush" }} ] }}"#,
            json_path_literal(&project)
        );
        setup_mock_crush_registry(&global_data.join("projects.json"), &projects_json);

        unsafe { std::env::set_var("CRUSH_GLOBAL_DATA", &global_data) };
        unsafe { std::env::remove_var("XDG_DATA_HOME") };

        let result = discover_crush_dbs(home.to_str().unwrap(), true);
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].db_path, project.join(".crush").join("crush.db"));

        let without_env_roots = discover_crush_dbs(home.to_str().unwrap(), false);
        assert!(
            without_env_roots.is_empty(),
            "CRUSH_GLOBAL_DATA must be ignored when env roots are disabled"
        );

        restore_env("CRUSH_GLOBAL_DATA", previous_global);
        restore_env("XDG_DATA_HOME", previous_xdg);
        restore_env("LOCALAPPDATA", previous_local_app_data);
    }

    #[test]
    #[serial]
    fn test_discover_crush_dbs_scans_windows_local_appdata_under_home() {
        let previous_global = std::env::var("CRUSH_GLOBAL_DATA").ok();
        let previous_xdg = std::env::var("XDG_DATA_HOME").ok();
        unsafe { std::env::remove_var("CRUSH_GLOBAL_DATA") };
        unsafe { std::env::remove_var("XDG_DATA_HOME") };

        let dir = TempDir::new().unwrap();
        let home = dir.path().join("home");
        let project = dir.path().join("project");
        fs::create_dir_all(project.join(".crush")).unwrap();
        File::create(project.join(".crush").join("crush.db")).unwrap();

        let projects_json = format!(
            r#"{{ "projects": [ {{ "path": {}, "data_dir": ".crush" }} ] }}"#,
            json_path_literal(&project)
        );
        setup_mock_crush_registry(
            &home.join("AppData/Local/crush/projects.json"),
            &projects_json,
        );

        let result = discover_crush_dbs(home.to_str().unwrap(), false);
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].db_path, project.join(".crush").join("crush.db"));

        restore_env("CRUSH_GLOBAL_DATA", previous_global);
        restore_env("XDG_DATA_HOME", previous_xdg);
    }

    #[test]
    #[serial]
    fn test_discover_crush_dbs_dedups_across_registry_candidates() {
        let previous_global = std::env::var("CRUSH_GLOBAL_DATA").ok();
        let previous_xdg = std::env::var("XDG_DATA_HOME").ok();
        let previous_local_app_data = std::env::var("LOCALAPPDATA").ok();
        unsafe { std::env::remove_var("LOCALAPPDATA") };

        let dir = TempDir::new().unwrap();
        let home = dir.path().join("home");
        let xdg = dir.path().join("xdg");
        let project = dir.path().join("project");
        fs::create_dir_all(project.join(".crush")).unwrap();
        File::create(project.join(".crush").join("crush.db")).unwrap();

        let projects_json = format!(
            r#"{{ "projects": [ {{ "path": {}, "data_dir": ".crush" }} ] }}"#,
            json_path_literal(&project)
        );
        setup_mock_crush_registry(&xdg.join("crush/projects.json"), &projects_json);
        setup_mock_crush_registry(
            &home.join("AppData/Local/crush/projects.json"),
            &projects_json,
        );

        unsafe { std::env::remove_var("CRUSH_GLOBAL_DATA") };
        unsafe { std::env::set_var("XDG_DATA_HOME", &xdg) };

        let result = discover_crush_dbs(home.to_str().unwrap(), true);
        assert_eq!(
            result.len(),
            1,
            "same crush.db reachable via multiple registries must be deduplicated"
        );

        restore_env("CRUSH_GLOBAL_DATA", previous_global);
        restore_env("XDG_DATA_HOME", previous_xdg);
        restore_env("LOCALAPPDATA", previous_local_app_data);
    }

    #[test]
    #[serial]
    fn test_scan_all_clients_crush_populates_crush_db_paths() {
        let mut env = EnvGuard::capture(&["XDG_DATA_HOME", "CRUSH_GLOBAL_DATA", "LOCALAPPDATA"]);
        env.remove("CRUSH_GLOBAL_DATA");
        env.remove("LOCALAPPDATA");

        let dir = TempDir::new().unwrap();
        let home = dir.path().join("home");
        let xdg = dir.path().join("xdg");
        let project = dir.path().join("project");
        let data_dir = project.join(".crush");

        fs::create_dir_all(xdg.join("crush")).unwrap();
        fs::create_dir_all(&data_dir).unwrap();
        File::create(data_dir.join("crush.db")).unwrap();

        let registry_path = xdg.join("crush").join("projects.json");
        let projects_json = format!(
            r#"{{
  "projects": [
    {{ "path": {}, "data_dir": ".crush" }}
  ]
}}"#,
            json_path_literal(&project)
        );
        setup_mock_crush_registry(&registry_path, &projects_json);

        env.set("XDG_DATA_HOME", &xdg);

        let result = scan_without_extra_dirs(home.to_str().unwrap(), &["crush".to_string()]);
        assert_eq!(
            result.crush_dbs,
            vec![CrushDbSource {
                db_path: data_dir.join("crush.db"),
                workspace_key: expected_workspace_key(&project),
                workspace_label: Some("project".to_string()),
            }]
        );
        assert!(result.get(ClientId::Crush).is_empty());
    }

    #[test]
    #[serial]
    fn test_scan_all_clients_headless_paths() {
        let mut env = EnvGuard::capture(&[
            "TOKSCALE_HEADLESS_DIR",
            "TOKSCALE_EXTRA_DIRS",
            "CODEX_HOME",
            "GEMINI_CLI_HOME",
        ]);
        env.remove("TOKSCALE_HEADLESS_DIR");
        env.remove("TOKSCALE_EXTRA_DIRS");
        env.remove("CODEX_HOME");
        env.remove("GEMINI_CLI_HOME");

        let dir = TempDir::new().unwrap();
        let home = dir.path();

        let mac_root = home
            .join("Library")
            .join("Application Support")
            .join("tokscale")
            .join("headless");

        fs::create_dir_all(mac_root.join("codex")).unwrap();
        File::create(mac_root.join("codex").join("codex.jsonl")).unwrap();
        fs::create_dir_all(mac_root.join("mcode")).unwrap();
        File::create(mac_root.join("mcode").join("mcode.jsonl")).unwrap();

        let result = scan_all_clients(
            home.to_str().unwrap(),
            &[
                "claude".to_string(),
                "codex".to_string(),
                "gemini".to_string(),
                "mcode".to_string(),
            ],
        );

        assert!(result.get(ClientId::Claude).is_empty());
        assert_eq!(result.get(ClientId::Codex).len(), 1);
        assert!(result.get(ClientId::Gemini).is_empty());
        assert_eq!(result.get(ClientId::Mcode).len(), 1);
    }

    #[test]
    #[serial]
    fn test_scan_all_clients_codex_with_env() {
        let previous_codex = std::env::var("CODEX_HOME").ok();

        let dir = TempDir::new().unwrap();
        let home = dir.path();
        setup_mock_codex_dir(home);

        // Set CODEX_HOME environment variable
        unsafe { std::env::set_var("CODEX_HOME", home.join(".codex")) };

        let result = scan_without_extra_dirs(home.to_str().unwrap(), &["codex".to_string()]);
        assert_eq!(result.get(ClientId::Codex).len(), 1);

        restore_env("CODEX_HOME", previous_codex);
    }

    #[test]
    #[serial]
    fn test_scan_all_clients_codex_home_override_ignores_codex_home_env() {
        let previous_codex = std::env::var("CODEX_HOME").ok();

        let dir = TempDir::new().unwrap();
        let home = dir.path().join("target-home");
        let conflicting = dir.path().join("conflicting-codex-home");
        setup_mock_codex_dir(&home);
        fs::create_dir_all(&conflicting).unwrap();

        unsafe { std::env::set_var("CODEX_HOME", &conflicting) };

        let result = scan_all_clients_with_env_strategy(
            home.to_str().unwrap(),
            &["codex".to_string()],
            false,
        );
        assert_eq!(result.get(ClientId::Codex).len(), 1);
        assert!(result.get(ClientId::Codex)[0].ends_with("session.jsonl"));
        assert!(result.get(ClientId::Codex)[0].starts_with(home.join(".codex")));

        restore_env("CODEX_HOME", previous_codex);
    }

    #[test]
    #[serial]
    fn test_scan_all_clients_codex_archived_sessions() {
        let previous_codex = std::env::var("CODEX_HOME").ok();

        let dir = TempDir::new().unwrap();
        let home = dir.path();
        setup_mock_codex_archived_dir(home);

        unsafe { std::env::set_var("CODEX_HOME", home.join(".codex")) };

        let result = scan_without_extra_dirs(home.to_str().unwrap(), &["codex".to_string()]);
        assert_eq!(result.get(ClientId::Codex).len(), 1);
        assert!(result.get(ClientId::Codex)[0].ends_with("archived.jsonl"));

        restore_env("CODEX_HOME", previous_codex);
    }

    #[test]
    #[serial]
    fn test_scan_all_clients_codex_sessions_and_archived() {
        let previous_codex = std::env::var("CODEX_HOME").ok();

        let dir = TempDir::new().unwrap();
        let home = dir.path();
        setup_mock_codex_dir(home);
        setup_mock_codex_archived_dir(home);

        unsafe { std::env::set_var("CODEX_HOME", home.join(".codex")) };

        let result = scan_without_extra_dirs(home.to_str().unwrap(), &["codex".to_string()]);
        assert_eq!(result.get(ClientId::Codex).len(), 2);

        restore_env("CODEX_HOME", previous_codex);
    }

    #[test]
    #[serial]
    fn scan_codex_compressed_transcripts_reaches_the_parser() {
        let dir = TempDir::new().unwrap();
        let sessions = dir.path().join(".codex/sessions");
        let archived = dir.path().join(".codex/archived_sessions");
        fs::create_dir_all(&sessions).unwrap();
        fs::create_dir_all(&archived).unwrap();
        let content = br#"{"timestamp":"2026-10-01T00:00:00Z","type":"turn_context","payload":{"model":"gpt-5"}}
{"timestamp":"2026-10-01T00:00:01Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":140,"cached_input_tokens":30,"output_tokens":20,"reasoning_output_tokens":10,"total_tokens":160},"last_token_usage":{"input_tokens":140,"cached_input_tokens":30,"output_tokens":20,"reasoning_output_tokens":10,"total_tokens":160}}}}"#;

        fs::write(
            sessions.join("rollout-1.jsonl.zst"),
            zstd::encode_all(&content[..], 0).unwrap(),
        )
        .unwrap();
        fs::write(
            archived.join("rollout-2.jsonl.zst"),
            zstd::encode_all(&content[..], 0).unwrap(),
        )
        .unwrap();
        fs::write(sessions.join("unrelated.zst"), b"not a session").unwrap();

        let mut env = EnvGuard::capture(&["CODEX_HOME"]);
        env.set("CODEX_HOME", dir.path().join(".codex"));
        let scan = scan_without_extra_dirs(dir.path().to_str().unwrap(), &["codex".to_string()]);

        assert_eq!(scan.get(ClientId::Codex).len(), 2);
        for path in scan.get(ClientId::Codex) {
            let messages = crate::sessions::codex::parse_codex_file(path);
            assert_eq!(messages.len(), 1);
            assert_eq!(messages[0].tokens.total(), 160);
        }
    }

    #[test]
    fn test_scan_all_clients_kimi() {
        let dir = TempDir::new().unwrap();
        let home = dir.path();
        setup_mock_kimi_dir(home);

        let result = scan_all_clients_with_env_strategy(
            home.to_str().unwrap(),
            &["kimi".to_string()],
            false,
        );
        assert_eq!(result.get(ClientId::Kimi).len(), 1);
        assert!(result.get(ClientId::Kimi)[0].ends_with("wire.jsonl"));
        assert!(result.get(ClientId::OpenCode).is_empty());
        assert!(result.get(ClientId::Claude).is_empty());
    }

    /// An explicit KIMI_CODE_HOME moves Kimi Code discovery to that root.
    #[test]
    #[serial]
    fn test_scan_all_clients_kimi_code_home_override() {
        let mut env = EnvGuard::capture(&["KIMI_CODE_HOME", "APPDATA"]);
        env.remove("APPDATA");
        let dir = TempDir::new().unwrap();
        let home = dir.path().join("home");
        let custom_root = dir.path().join("custom-kimi-code");
        let wire = setup_mock_kimi_code_dir(&custom_root);
        env.set("KIMI_CODE_HOME", &custom_root);

        let result = scan_without_extra_dirs(home.to_str().unwrap(), &["kimi".to_string()]);

        assert_eq!(result.get(ClientId::Kimi), &vec![wire]);
    }

    /// Only *blank* values are reinterpreted. A non-blank value is used
    /// verbatim, so a root whose name carries surrounding whitespace still
    /// resolves — trimming the value here would silently miss it.
    #[test]
    #[serial]
    // Unix-only because the fixture cannot exist on Windows: a directory name
    // ending in a space is not addressable there. `CreateDirectoryW` strips the
    // trailing space, so `<tmp>\ padded-kimi-code ` becomes
    // `<tmp>\ padded-kimi-code`, and the very next call — which carries that
    // component in the middle of a longer path, where no stripping happens —
    // fails with ERROR_PATH_NOT_FOUND. The claim being made here (a padded
    // KIMI_CODE_HOME is honored verbatim rather than trimmed) is also one
    // Windows cannot violate: the OS trims the name before tokscale sees a
    // directory at all.
    #[cfg(unix)]
    fn test_scan_all_clients_kimi_code_home_override_is_not_trimmed() {
        let mut env = EnvGuard::capture(&["KIMI_CODE_HOME"]);
        let dir = TempDir::new().unwrap();
        let home = dir.path().join("home");
        let padded_root = dir.path().join(" padded-kimi-code ");
        let wire = setup_mock_kimi_code_dir(&padded_root);
        env.set("KIMI_CODE_HOME", &padded_root);

        let result = scan_without_extra_dirs(home.to_str().unwrap(), &["kimi".to_string()]);

        assert_eq!(result.get(ClientId::Kimi), &vec![wire]);
    }

    /// A blank KIMI_CODE_HOME — empty or whitespace-only, which is how
    /// shells export an optional variable that was never given a value — means
    /// "unset". Without this, `format!("{}/sessions", "")` walks the
    /// root-level `/sessions` and the user's real sessions go unreported.
    #[test]
    #[serial]
    fn test_scan_all_clients_kimi_code_home_blank_falls_back_to_home() {
        for blank in ["", "   ", "\t\n"] {
            let mut env = EnvGuard::capture(&["KIMI_CODE_HOME", "APPDATA"]);
            env.remove("APPDATA");
            let dir = TempDir::new().unwrap();
            let home = dir.path();
            let wire = setup_mock_kimi_code_dir(&home.join(".kimi-code"));
            env.set("KIMI_CODE_HOME", blank);

            let result = scan_without_extra_dirs(home.to_str().unwrap(), &["kimi".to_string()]);

            assert_eq!(
                result.get(ClientId::Kimi),
                &vec![wire],
                "KIMI_CODE_HOME={:?} must fall back to <home>/.kimi-code",
                blank
            );
        }
    }

    /// use_env_roots=false keeps `--home` authoritative: KIMI_CODE_HOME is
    /// never consulted, blank or not.
    #[test]
    #[serial]
    fn test_scan_all_clients_kimi_code_home_ignored_without_env_roots() {
        let mut env = EnvGuard::capture(&["KIMI_CODE_HOME"]);
        let dir = TempDir::new().unwrap();
        let home = dir.path().join("home");
        let conflicting = dir.path().join("conflicting-kimi-code");
        let wire = setup_mock_kimi_code_dir(&home.join(".kimi-code"));
        setup_mock_kimi_code_dir(&conflicting);
        env.set("KIMI_CODE_HOME", &conflicting);

        let result = scan_all_clients_with_env_strategy(
            home.to_str().unwrap(),
            &["kimi".to_string()],
            false,
        );

        assert_eq!(result.get(ClientId::Kimi), &vec![wire]);
    }

    /// Kimi Work uses the same wire protocol under the desktop app-data tree,
    /// with both conversation and title-generation sessions preserved as
    /// separate files.
    #[test]
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    fn test_scan_all_clients_kimi_work_discovers_conv_and_ctitle_sessions() {
        let dir = TempDir::new().unwrap();
        let home = dir.path();
        let conv = kimi_work_test_wire(home, "conv-4e171339d10b9954d0fc24da");
        let ctitle = kimi_work_test_wire(home, "ctitle-01a01fe5-e170-765c-a1b3-c4daad0cda13");
        let wire = concat!(
            "{\"type\":\"llm.request\",\"model\":\"k2d6-agent\",\"time\":1780319377000}\n",
            "{\"type\":\"usage.record\",\"model\":\"k2d6-agent\",\"usage\":{\"inputOther\":100,\"output\":10,\"inputCacheRead\":0,\"inputCacheCreation\":0},\"usageScope\":\"turn\",\"time\":1780319377010}\n"
        );
        for path in [&conv, &ctitle] {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, wire).unwrap();
        }

        let result = scan_all_clients_with_env_strategy(
            home.to_str().unwrap(),
            &["kimi".to_string()],
            false,
        );
        let kimi_files = result.get(ClientId::Kimi);
        assert_eq!(kimi_files.len(), 2);
        assert!(kimi_files.contains(&conv));
        assert!(kimi_files.contains(&ctitle));
    }

    /// The home-relative Work root is always included; the environment-selected
    /// root is only included for normal scans where environment roots are enabled.
    #[test]
    #[serial]
    #[cfg(target_os = "windows")]
    fn test_scan_all_clients_kimi_work_respects_env_roots() {
        let mut env = EnvGuard::capture(&[
            "APPDATA",
            "KIMI_CODE_HOME",
            "TOKSCALE_EXTRA_DIRS",
            "TOKSCALE_HEADLESS_DIR",
        ]);
        env.remove("KIMI_CODE_HOME");
        env.remove("TOKSCALE_EXTRA_DIRS");
        env.remove("TOKSCALE_HEADLESS_DIR");
        let dir = TempDir::new().unwrap();
        let home = dir.path().join("home");
        let work_literal = kimi_work_test_wire(&home, "conv-session-work-1");
        fs::create_dir_all(work_literal.parent().unwrap()).unwrap();
        File::create(&work_literal).unwrap();

        let conflicting = dir.path().join("conflicting-appdata");
        let conflict_wire = kimi_work_appdata_test_wire(&conflicting, "ctitle-session-work-2");
        fs::create_dir_all(conflict_wire.parent().unwrap()).unwrap();
        File::create(&conflict_wire).unwrap();
        env.set("APPDATA", &conflicting);

        let result = scan_all_clients_with_env_strategy(
            home.to_str().unwrap(),
            &["kimi".to_string()],
            false,
        );
        let kimi_files = result.get(ClientId::Kimi);
        assert_eq!(kimi_files.len(), 1);
        assert!(kimi_files.contains(&work_literal));
        assert!(
            !kimi_files.contains(&conflict_wire),
            "APPDATA-driven Work root must be ignored when --home is authoritative"
        );

        let result =
            scan_all_clients_with_env_strategy(home.to_str().unwrap(), &["kimi".to_string()], true);
        let kimi_files = result.get(ClientId::Kimi);
        assert_eq!(kimi_files.len(), 2);
        assert!(kimi_files.contains(&work_literal));
        assert!(kimi_files.contains(&conflict_wire));

        let share_dir = dir.path().join("custom-share");
        let config_path = conflicting.join("kimi-desktop").join("daimon-storage.json");
        fs::create_dir_all(config_path.parent().unwrap()).unwrap();
        fs::write(
            &config_path,
            serde_json::json!({"shareDir": share_dir.to_string_lossy()}).to_string(),
        )
        .unwrap();

        let configured_wire = super::join_native_path(
            &share_dir,
            "daimon/runtime/kimi-code/home/sessions/wd_workspace_c107cac82a87/conv-configured-share/agents/main/wire.jsonl",
        );
        fs::create_dir_all(configured_wire.parent().unwrap()).unwrap();
        File::create(&configured_wire).unwrap();

        let result =
            scan_all_clients_with_env_strategy(home.to_str().unwrap(), &["kimi".to_string()], true);
        let kimi_files = result.get(ClientId::Kimi);
        assert_eq!(kimi_files.len(), 2);
        assert!(kimi_files.contains(&work_literal));
        assert!(kimi_files.contains(&configured_wire));
        assert!(!kimi_files.contains(&conflict_wire));
    }

    /// Kimi Work ships as a desktop-only build; a Linux home must not cause a
    /// similarly named application-data tree to be scanned as Kimi Work.
    #[test]
    #[cfg(target_os = "linux")]
    fn test_scan_all_clients_kimi_work_is_not_discovered_on_linux() {
        let dir = TempDir::new().unwrap();
        let wire = dir.path().join(
            "Library/Application Support/kimi-desktop/daimon-share/daimon/runtime/kimi-code/home/sessions/wd_workspace_c107cac82a87/conv-linux-session/agents/main/wire.jsonl",
        );
        fs::create_dir_all(wire.parent().unwrap()).unwrap();
        File::create(&wire).unwrap();

        let result = scan_all_clients_with_env_strategy(
            dir.path().to_str().unwrap(),
            &["kimi".to_string()],
            false,
        );

        assert!(result.get(ClientId::Kimi).is_empty());
    }

    /// Kimi Work lays sessions out under the desktop app-data root exactly like
    /// Kimi Code: `<work-root>/wd_<workspace>_<hash>/<conv-*|ctitle-*>/agents/main/wire.jsonl`.
    /// `<work-root>` is the platform app-data location produced by
    /// [`kimi_work_roots`] for a home-relative scan.
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    fn kimi_work_test_wire(home: &std::path::Path, session_id: &str) -> PathBuf {
        let work_root = if cfg!(target_os = "macos") {
            home.join("Library").join("Application Support")
        } else {
            home.join("AppData").join("Roaming")
        };
        kimi_work_wire_from_root(&work_root, session_id)
    }

    #[cfg(target_os = "windows")]
    fn kimi_work_appdata_test_wire(app_data: &std::path::Path, session_id: &str) -> PathBuf {
        kimi_work_wire_from_root(app_data, session_id)
    }

    // Both callers are gated to macos/windows, so without a matching gate this
    // helper is compiled with zero callers on linux and warns there.
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    fn kimi_work_wire_from_root(root: &std::path::Path, session_id: &str) -> PathBuf {
        super::join_native_path(
            root,
            &format!(
                "kimi-desktop/daimon-share/daimon/runtime/kimi-code/home/sessions/wd_workspace_c107cac82a87/{session_id}/agents/main/wire.jsonl"
            ),
        )
    }

    #[test]
    fn test_scan_all_clients_grok() {
        let dir = TempDir::new().unwrap();
        let home = dir.path();
        setup_mock_grok_dir(home);

        let unified_dir = home.join(".grok/logs");
        fs::create_dir_all(&unified_dir).unwrap();
        let unified_log = unified_dir.join("unified.jsonl");
        File::create(&unified_log).unwrap();
        let nested_dir = unified_dir.join("archive");
        fs::create_dir_all(&nested_dir).unwrap();
        let nested_log = nested_dir.join("unified.jsonl");
        File::create(&nested_log).unwrap();

        let result = scan_all_clients_with_env_strategy(
            home.to_str().unwrap(),
            &["grok".to_string()],
            false,
        );
        let grok_files = result.get(ClientId::Grok);
        assert_eq!(grok_files.len(), 2);
        assert!(grok_files
            .iter()
            .any(|path| path.ends_with("updates.jsonl")));
        assert!(grok_files.iter().any(|path| path == &unified_log));
        assert!(!grok_files.iter().any(|path| path == &nested_log));
        assert!(result.get(ClientId::OpenCode).is_empty());
        assert!(result.get(ClientId::Claude).is_empty());
    }

    #[test]
    fn test_scan_all_clients_jcode() {
        let dir = TempDir::new().unwrap();
        let home = dir.path();
        setup_mock_jcode_dir(home);

        let result = scan_all_clients_with_env_strategy(
            home.to_str().unwrap(),
            &["jcode".to_string()],
            false,
        );
        assert_eq!(result.get(ClientId::Jcode).len(), 1);
        assert!(result.get(ClientId::Jcode)[0].ends_with("session_fixture.json"));
        assert!(result.get(ClientId::OpenCode).is_empty());
        assert!(result.get(ClientId::Claude).is_empty());
    }

    #[test]
    fn test_scan_all_clients_muse() {
        let dir = TempDir::new().unwrap();
        let home = dir.path();
        setup_mock_muse_dir(home);

        let result = scan_all_clients_with_env_strategy(
            home.to_str().unwrap(),
            &["muse".to_string()],
            false,
        );
        let files = result.get(ClientId::Muse);
        assert_eq!(files.len(), 2);
        assert!(files.iter().all(|path| path.ends_with("session.jsonl")));
        assert!(files.iter().any(|path| path
            .parent()
            .and_then(|parent| parent.file_name())
            .and_then(|name| name.to_str())
            == Some("session-fixture")));
        assert!(result.get(ClientId::OpenCode).is_empty());
        assert!(result.get(ClientId::Claude).is_empty());
    }

    #[test]
    fn test_scan_all_clients_roocode() {
        let dir = TempDir::new().unwrap();
        let home = dir.path();
        setup_mock_roocode_dir(home);

        let result = scan_all_clients_with_env_strategy(
            home.to_str().unwrap(),
            &["roocode".to_string()],
            false,
        );
        assert_eq!(result.get(ClientId::RooCode).len(), 4);
        assert!(result
            .get(ClientId::RooCode)
            .iter()
            .all(|p| p.ends_with("ui_messages.json")));
    }

    #[test]
    fn test_scan_all_clients_kilocode() {
        let dir = TempDir::new().unwrap();
        let home = dir.path();
        setup_mock_kilocode_dir(home);

        let result = scan_all_clients_with_env_strategy(
            home.to_str().unwrap(),
            &["kilocode".to_string()],
            false,
        );
        assert_eq!(result.get(ClientId::KiloCode).len(), 4);
        assert!(result
            .get(ClientId::KiloCode)
            .iter()
            .all(|p| p.ends_with("ui_messages.json")));
    }

    #[test]
    fn test_scan_all_clients_cline() {
        let dir = TempDir::new().unwrap();
        let home = dir.path();
        setup_mock_cline_dir(home);

        let result = scan_all_clients_with_env_strategy(
            home.to_str().unwrap(),
            &["cline".to_string()],
            false,
        );
        assert_eq!(result.get(ClientId::Cline).len(), 4);
        assert!(result
            .get(ClientId::Cline)
            .iter()
            .all(|p| p.ends_with("ui_messages.json")));
    }

    #[test]
    fn test_scan_all_clients_cline_cli() {
        let dir = TempDir::new().unwrap();
        let home = dir.path();
        setup_mock_cline_cli_dir(&home.join(".cline/data"));

        let result = scan_all_clients_with_env_strategy(
            home.to_str().unwrap(),
            &["cline".to_string()],
            false,
        );
        assert_eq!(result.get(ClientId::Cline).len(), 1);
        assert!(result.get(ClientId::Cline)[0]
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.ends_with(".messages.json")));
    }

    #[test]
    #[serial]
    fn test_scan_all_clients_cline_cli_session_data_dir_takes_precedence() {
        let mut env = EnvGuard::capture(&["CLINE_SESSION_DATA_DIR", "CLINE_DATA_DIR", "CLINE_DIR"]);
        let dir = TempDir::new().unwrap();
        let home = dir.path().join("home");
        let session_data_dir = dir.path().join("custom-cline-sessions");
        let data_dir = dir.path().join("custom-cline-data");
        let cline_dir = dir.path().join("custom-cline");

        setup_mock_cline_cli_session_root(&session_data_dir);
        setup_mock_cline_cli_dir(&data_dir);
        setup_mock_cline_cli_dir(&cline_dir.join("data"));
        setup_mock_cline_cli_dir(&home.join(".cline/data"));
        env.set("CLINE_SESSION_DATA_DIR", &session_data_dir);
        env.set("CLINE_DATA_DIR", &data_dir);
        env.set("CLINE_DIR", &cline_dir);

        let result = scan_all_clients_with_env_strategy(
            home.to_str().unwrap(),
            &["cline".to_string()],
            true,
        );
        let expected = session_data_dir.join("cli-session/cli-session.messages.json");

        assert_eq!(result.get(ClientId::Cline), &vec![expected]);
    }

    #[test]
    #[serial]
    fn test_scan_all_clients_cline_cli_uses_data_dir_override() {
        let mut env = EnvGuard::capture(&["CLINE_SESSION_DATA_DIR", "CLINE_DATA_DIR", "CLINE_DIR"]);
        env.remove("CLINE_SESSION_DATA_DIR");
        env.remove("CLINE_DIR");
        let dir = TempDir::new().unwrap();
        let home = dir.path().join("home");
        let data_dir = dir.path().join("custom-cline-data");
        let cline_dir = dir.path().join("custom-cline");

        setup_mock_cline_cli_dir(&data_dir);
        setup_mock_cline_cli_dir(&cline_dir.join("data"));
        setup_mock_cline_cli_dir(&home.join(".cline/data"));
        env.set("CLINE_DATA_DIR", &data_dir);
        env.set("CLINE_DIR", &cline_dir);

        let result = scan_all_clients_with_env_strategy(
            home.to_str().unwrap(),
            &["cline".to_string()],
            true,
        );
        let expected = data_dir.join("sessions/cli-session/cli-session.messages.json");

        assert_eq!(result.get(ClientId::Cline), &vec![expected]);
    }

    #[test]
    #[serial]
    fn test_scan_all_clients_cline_cli_uses_cline_dir_override() {
        let mut env = EnvGuard::capture(&["CLINE_SESSION_DATA_DIR", "CLINE_DATA_DIR", "CLINE_DIR"]);
        env.remove("CLINE_SESSION_DATA_DIR");
        env.remove("CLINE_DATA_DIR");
        let dir = TempDir::new().unwrap();
        let home = dir.path().join("home");
        let cline_dir = dir.path().join("custom-cline");

        setup_mock_cline_cli_dir(&cline_dir.join("data"));
        setup_mock_cline_cli_dir(&home.join(".cline/data"));
        env.set("CLINE_DIR", &cline_dir);

        let result = scan_all_clients_with_env_strategy(
            home.to_str().unwrap(),
            &["cline".to_string()],
            true,
        );
        let expected = cline_dir.join("data/sessions/cli-session/cli-session.messages.json");

        assert_eq!(result.get(ClientId::Cline), &vec![expected]);
    }

    #[test]
    #[serial]
    fn test_scan_all_clients_cline_cli_ignores_env_roots_when_disabled() {
        let mut env = EnvGuard::capture(&["CLINE_SESSION_DATA_DIR", "CLINE_DATA_DIR", "CLINE_DIR"]);
        let dir = TempDir::new().unwrap();
        let home = dir.path().join("home");
        let session_data_dir = dir.path().join("custom-cline-sessions");
        let data_dir = dir.path().join("custom-cline-data");
        let cline_dir = dir.path().join("custom-cline");

        setup_mock_cline_cli_session_root(&session_data_dir);
        setup_mock_cline_cli_dir(&data_dir);
        setup_mock_cline_cli_dir(&cline_dir.join("data"));
        setup_mock_cline_cli_dir(&home.join(".cline/data"));
        env.set("CLINE_SESSION_DATA_DIR", &session_data_dir);
        env.set("CLINE_DATA_DIR", &data_dir);
        env.set("CLINE_DIR", &cline_dir);

        let result = scan_all_clients_with_env_strategy(
            home.to_str().unwrap(),
            &["cline".to_string()],
            false,
        );
        let expected = home.join(".cline/data/sessions/cli-session/cli-session.messages.json");

        assert_eq!(result.get(ClientId::Cline), &vec![expected]);
    }

    #[test]
    #[serial]
    fn test_scan_all_clients_cline_cli_whitespace_data_dir_uses_default() {
        let mut env = EnvGuard::capture(&["CLINE_SESSION_DATA_DIR", "CLINE_DATA_DIR", "CLINE_DIR"]);
        env.remove("CLINE_SESSION_DATA_DIR");
        env.remove("CLINE_DIR");
        let dir = TempDir::new().unwrap();
        let home = dir.path();
        setup_mock_cline_cli_dir(&home.join(".cline/data"));
        env.set("CLINE_DATA_DIR", " \t ");

        let result = scan_all_clients_with_env_strategy(
            home.to_str().unwrap(),
            &["cline".to_string()],
            true,
        );
        let expected = home.join(".cline/data/sessions/cli-session/cli-session.messages.json");

        assert_eq!(result.get(ClientId::Cline), &vec![expected]);
    }

    #[test]
    fn test_parse_extra_dirs_basic() {
        let enabled: HashSet<ClientId> = [ClientId::Claude, ClientId::OpenClaw]
            .iter()
            .copied()
            .collect();
        let dirs = parse_extra_dirs("claude:/tmp/mac-sessions,openclaw:/tmp/oc-extra", &enabled);
        assert_eq!(dirs.len(), 2);
        assert_eq!(dirs[0].0, ClientId::Claude);
        assert_eq!(dirs[0].1, "/tmp/mac-sessions");
        assert_eq!(dirs[1].0, ClientId::OpenClaw);
        assert_eq!(dirs[1].1, "/tmp/oc-extra");
    }

    #[test]
    fn test_parse_extra_dirs_filters_disabled_clients() {
        let enabled: HashSet<ClientId> = [ClientId::Claude].iter().copied().collect();
        let dirs = parse_extra_dirs(
            "claude:/tmp/mac-sessions,gemini:/tmp/gemini-extra",
            &enabled,
        );
        assert_eq!(dirs.len(), 1);
        assert_eq!(dirs[0].0, ClientId::Claude);
    }

    #[test]
    fn test_parse_extra_dirs_skips_unsupported_clients() {
        let enabled: HashSet<ClientId> =
            [ClientId::Claude, ClientId::Kilo].iter().copied().collect();
        let dirs = parse_extra_dirs("claude:/tmp/mac-sessions,kilo:/tmp/kilo", &enabled);
        assert_eq!(dirs.len(), 1);
        assert_eq!(dirs[0].0, ClientId::Claude);
        assert_eq!(dirs[0].1, "/tmp/mac-sessions");
    }

    #[test]
    fn test_parse_extra_dirs_empty_string() {
        let enabled: HashSet<ClientId> = ClientId::iter().collect();
        let dirs = parse_extra_dirs("", &enabled);
        assert!(dirs.is_empty());
    }

    #[test]
    fn test_parse_extra_dirs_invalid_client() {
        let enabled: HashSet<ClientId> = ClientId::iter().collect();
        let dirs = parse_extra_dirs("nonexistent:/tmp/foo", &enabled);
        assert!(dirs.is_empty());
    }

    #[test]
    #[serial]
    fn test_scan_all_clients_with_extra_dirs() {
        let previous = std::env::var("TOKSCALE_EXTRA_DIRS").ok();

        let dir = TempDir::new().unwrap();
        let home = dir.path();

        // Setup default Claude dir
        setup_mock_claude_dir(home);

        // Setup extra dir with additional session files
        let extra_dir = TempDir::new().unwrap();
        let extra_project = extra_dir.path().join("mac-project");
        fs::create_dir_all(&extra_project).unwrap();
        File::create(extra_project.join("extra-session.jsonl")).unwrap();

        unsafe {
            std::env::set_var(
                "TOKSCALE_EXTRA_DIRS",
                format!("claude:{}", extra_dir.path().to_string_lossy()),
            )
        };

        let result = scan_all_clients(home.to_str().unwrap(), &["claude".to_string()]);
        // 1 from default path + 1 from extra dir
        assert_eq!(result.get(ClientId::Claude).len(), 2);

        restore_env("TOKSCALE_EXTRA_DIRS", previous);
    }

    fn setup_mock_codebuff_chat(base: &Path, channel: &str, chat_id: &str) -> PathBuf {
        let chat_dir = base
            .join(".config")
            .join(channel)
            .join("projects")
            .join("sandbox")
            .join("chats")
            .join(chat_id);
        fs::create_dir_all(&chat_dir).unwrap();
        let file_path = chat_dir.join("chat-messages.json");
        let mut file = File::create(&file_path).unwrap();
        writeln!(file, "[]").unwrap();
        file_path
    }

    #[test]
    #[serial]
    fn test_scan_all_clients_codebuff_walks_all_three_channels_by_default() {
        let previous = std::env::var("CODEBUFF_DATA_DIR").ok();
        unsafe { std::env::remove_var("CODEBUFF_DATA_DIR") };

        let dir = TempDir::new().unwrap();
        let home = dir.path();
        setup_mock_codebuff_chat(home, "manicode", "2025-12-14T10-00-00.000Z");
        setup_mock_codebuff_chat(home, "manicode-dev", "2025-12-14T11-00-00.000Z");
        setup_mock_codebuff_chat(home, "manicode-staging", "2025-12-14T12-00-00.000Z");

        let result = scan_without_extra_dirs(home.to_str().unwrap(), &["codebuff".to_string()]);
        assert_eq!(result.get(ClientId::Codebuff).len(), 3);

        restore_env("CODEBUFF_DATA_DIR", previous);
    }

    #[test]
    #[serial]
    fn test_scan_all_clients_codebuff_empty_env_var_falls_back_to_default_channels() {
        let previous = std::env::var("CODEBUFF_DATA_DIR").ok();
        // Regression: a whitespace-only override used to produce zero scan
        // roots because the `Some(_)` branch was taken and then skipped.
        unsafe { std::env::set_var("CODEBUFF_DATA_DIR", "   ") };

        let dir = TempDir::new().unwrap();
        let home = dir.path();
        setup_mock_codebuff_chat(home, "manicode", "2025-12-14T10-00-00.000Z");
        setup_mock_codebuff_chat(home, "manicode-dev", "2025-12-14T11-00-00.000Z");

        let result = scan_without_extra_dirs(home.to_str().unwrap(), &["codebuff".to_string()]);
        assert_eq!(result.get(ClientId::Codebuff).len(), 2);

        restore_env("CODEBUFF_DATA_DIR", previous);
    }

    #[test]
    fn join_native_preserves_an_absolute_root() {
        // `PathBuf::push` on an empty buffer emits no leading separator, so a
        // caller that strips the trailing `/` from a root of `/` turns an
        // absolute scan root into a cwd-relative one. Nothing about the join
        // needs that strip: a trailing separator is collapsed either way.
        #[cfg(unix)]
        {
            assert_eq!(join_native("/", "projects"), "/projects");
            assert_eq!(join_native("/foo/", "projects"), "/foo/projects");
            assert_eq!(join_native("/foo", "projects"), "/foo/projects");
        }
        // An empty root is the shape that produced the relative path.
        assert_eq!(join_native("", "projects"), "projects");
    }

    #[test]
    #[serial]
    fn test_scan_all_clients_codebuff_override_root_may_end_in_a_separator() {
        let previous = std::env::var("CODEBUFF_DATA_DIR").ok();

        let dir = TempDir::new().unwrap();
        let home = dir.path();
        let override_root = dir.path().join("custom-codebuff");
        let override_chat_dir = override_root
            .join("projects")
            .join("sandbox")
            .join("chats")
            .join("2025-12-14T11-00-00.000Z");
        fs::create_dir_all(&override_chat_dir).unwrap();
        File::create(override_chat_dir.join("chat-messages.json")).unwrap();

        // Trailing separator: the reason the call site used to trim.
        unsafe {
            std::env::set_var(
                "CODEBUFF_DATA_DIR",
                format!("{}/", override_root.to_string_lossy()),
            )
        };

        let result = scan_without_extra_dirs(home.to_str().unwrap(), &["codebuff".to_string()]);
        assert_eq!(result.get(ClientId::Codebuff).len(), 1);

        restore_env("CODEBUFF_DATA_DIR", previous);
    }

    #[test]
    #[serial]
    fn test_scan_all_clients_codebuff_honours_explicit_env_override() {
        let previous = std::env::var("CODEBUFF_DATA_DIR").ok();

        let dir = TempDir::new().unwrap();
        let home = dir.path();
        // Default-channel data that should NOT be picked up when the env is set.
        setup_mock_codebuff_chat(home, "manicode", "2025-12-14T10-00-00.000Z");
        // Override target (lives OUTSIDE ~/.config to prove the override wins).
        let override_root = dir.path().join("custom-codebuff");
        let override_chat_dir = override_root
            .join("projects")
            .join("sandbox")
            .join("chats")
            .join("2025-12-14T11-00-00.000Z");
        fs::create_dir_all(&override_chat_dir).unwrap();
        File::create(override_chat_dir.join("chat-messages.json")).unwrap();

        unsafe {
            std::env::set_var(
                "CODEBUFF_DATA_DIR",
                override_root.to_string_lossy().as_ref(),
            )
        };

        let result = scan_without_extra_dirs(home.to_str().unwrap(), &["codebuff".to_string()]);
        assert_eq!(result.get(ClientId::Codebuff).len(), 1);
        assert!(result.get(ClientId::Codebuff)[0]
            .to_string_lossy()
            .contains("custom-codebuff"));

        restore_env("CODEBUFF_DATA_DIR", previous);
    }

    #[test]
    #[serial]
    fn test_scan_all_clients_freebuff_enables_shared_manicode_scan() {
        let mut env = EnvGuard::capture(&["FREEBUFF_DATA_DIR", "CODEBUFF_DATA_DIR"]);
        env.remove("FREEBUFF_DATA_DIR");
        env.remove("CODEBUFF_DATA_DIR");

        let dir = TempDir::new().unwrap();
        let home = dir.path();
        setup_mock_codebuff_chat(home, "manicode", "2025-12-14T10-00-00.000Z");

        // Freebuff shares Codebuff's manicode layout, so enabling it alone must
        // still walk the shared root (populating the Codebuff scan vector) for
        // the estimated Freebuff parser in lib.rs to have files to read.
        let result = scan_without_extra_dirs(home.to_str().unwrap(), &["freebuff".to_string()]);
        assert_eq!(result.get(ClientId::Codebuff).len(), 1);
    }

    #[test]
    #[serial]
    fn test_freebuff_fallback_does_not_defeat_codebuff_data_dir_exclusivity() {
        // CODEBUFF_DATA_DIR is documented as exclusive: point it somewhere and
        // the default ~/.config/manicode channels are not scanned. Freebuff
        // writes into that same tree, so with only CODEBUFF_DATA_DIR set it has
        // to follow the redirect. Falling back to the default channel roots for
        // the Freebuff half of an all-clients run would re-scan the very
        // directory the user redirected away from.
        let mut env = EnvGuard::capture(&["FREEBUFF_DATA_DIR", "CODEBUFF_DATA_DIR"]);
        env.remove("FREEBUFF_DATA_DIR");

        let dir = TempDir::new().unwrap();
        let home = dir.path();
        // The default location the user redirected away from.
        setup_mock_codebuff_chat(home, "manicode", "2025-12-14T10-00-00.000Z");

        // The redirect target, with its own chat.
        let override_home = TempDir::new().unwrap();
        let override_root = override_home.path().join("elsewhere");
        let redirected_chat = override_root
            .join("projects")
            .join("sandbox")
            .join("chats")
            .join("2025-12-14T11-00-00.000Z");
        fs::create_dir_all(&redirected_chat).unwrap();
        writeln!(
            File::create(redirected_chat.join("chat-messages.json")).unwrap(),
            "[]"
        )
        .unwrap();
        env.set(
            "CODEBUFF_DATA_DIR",
            override_root.to_string_lossy().as_ref(),
        );

        let result = scan_without_extra_dirs(
            home.to_str().unwrap(),
            &["codebuff".to_string(), "freebuff".to_string()],
        );

        let found = result.get(ClientId::Codebuff);
        assert_eq!(
            found.len(),
            1,
            "only the redirected root should be scanned, got {found:?}"
        );
        assert!(
            !found[0].to_string_lossy().contains("manicode"),
            "the default manicode root must not be re-scanned via the Freebuff \
             fallback, got {found:?}"
        );
    }

    #[test]
    #[serial]
    fn test_scan_all_clients_codebuff_ignores_freebuff_override_when_not_enabled() {
        let mut env = EnvGuard::capture(&["FREEBUFF_DATA_DIR", "CODEBUFF_DATA_DIR"]);
        env.remove("CODEBUFF_DATA_DIR");
        let override_dir = TempDir::new().unwrap();
        // The Freebuff override must NOT redirect a codebuff-only scan: each
        // client resolves only its own override (see the shared-manicode scan).
        unsafe {
            std::env::set_var(
                "FREEBUFF_DATA_DIR",
                override_dir.path().to_string_lossy().as_ref(),
            )
        };

        let dir = TempDir::new().unwrap();
        let home = dir.path();
        setup_mock_codebuff_chat(home, "manicode", "2025-12-14T10-00-00.000Z");

        let result = scan_without_extra_dirs(home.to_str().unwrap(), &["codebuff".to_string()]);
        assert_eq!(result.get(ClientId::Codebuff).len(), 1);
        // Compare against a natively joined suffix: scan roots are built with
        // `join_native`, so this path is `manicode\projects` on Windows and a
        // hardcoded `manicode/projects` never matches there.
        let found = result.get(ClientId::Codebuff)[0]
            .to_string_lossy()
            .into_owned();
        assert!(
            found.contains(&join_native("manicode", "projects")),
            "expected the default manicode root, got {found}"
        );
    }

    #[test]
    #[serial]
    fn test_scan_all_clients_ignores_extra_dirs_when_env_roots_disabled() {
        let previous = std::env::var("TOKSCALE_EXTRA_DIRS").ok();

        let dir = TempDir::new().unwrap();
        let home = dir.path();
        setup_mock_claude_dir(home);

        let extra_dir = TempDir::new().unwrap();
        let extra_project = extra_dir.path().join("mac-project");
        fs::create_dir_all(&extra_project).unwrap();
        File::create(extra_project.join("extra-session.jsonl")).unwrap();

        unsafe {
            std::env::set_var(
                "TOKSCALE_EXTRA_DIRS",
                format!("claude:{}", extra_dir.path().to_string_lossy()),
            )
        };

        let result = scan_all_clients_with_env_strategy(
            home.to_str().unwrap(),
            &["claude".to_string()],
            false,
        );
        assert_eq!(result.get(ClientId::Claude).len(), 1);

        restore_env("TOKSCALE_EXTRA_DIRS", previous);
    }

    /// Verify that an extra scan path outside $HOME does not abort the scan.
    /// `warn_if_escapes_home` must only warn, never block.
    #[test]
    #[serial]
    fn test_extra_scan_path_outside_home_does_not_block_scan() {
        let fake_home = TempDir::new().unwrap();
        let outside_home = TempDir::new().unwrap();
        let outside_path = outside_home.path();
        assert!(!outside_path.starts_with(fake_home.path()));

        // Populate with a valid session file so the scanner has something to find.
        let session_dir = outside_path.join("sessions");
        fs::create_dir_all(&session_dir).unwrap();
        File::create(session_dir.join("session-abc123.json")).unwrap();

        // Set TOKSCALE_EXTRA_DIRS to point claude at the outside path.
        let previous = std::env::var("TOKSCALE_EXTRA_DIRS").ok();
        unsafe {
            std::env::set_var(
                "TOKSCALE_EXTRA_DIRS",
                format!("claude:{}", outside_path.to_string_lossy()),
            )
        };

        // The scan must complete without panicking.
        let _result = scan_all_clients_with_env_strategy(
            fake_home.path().to_str().unwrap(),
            &["claude".to_string()],
            true, // use_env_roots = true so TOKSCALE_EXTRA_DIRS is picked up
        );

        restore_env("TOKSCALE_EXTRA_DIRS", previous);
        // No assertion on result.get(ClientId::Claude) — the outside dir might
        // not match the expected file patterns. The test goal is only liveness:
        // the scan must not panic when an extra path escapes $HOME.
    }
    /// Write a gjc session JSONL file at
    /// <home>/.gjc/agent/sessions/<slug>/<name> and return its path.
    fn setup_mock_gjc_session(home: &Path, slug: &str, name: &str) -> PathBuf {
        let dir = home.join(".gjc/agent/sessions").join(slug);
        fs::create_dir_all(&dir).unwrap();
        let file_path = dir.join(name);
        File::create(&file_path).unwrap();
        file_path
    }

    #[test]
    #[serial]
    fn test_gjc_discovery_recursive_glob_depth1_and_depth2() {
        let dir = TempDir::new().unwrap();
        let home = dir.path();
        // depth 1: <slug>/<id>.jsonl
        setup_mock_gjc_session(home, "--work--proj--", "sess-001.jsonl");
        // depth 2: <slug>/<session>/N-Pass.jsonl
        let depth2 = home.join(".gjc/agent/sessions/--work--proj--/sess-001");
        fs::create_dir_all(&depth2).unwrap();
        File::create(depth2.join("0-Pass.jsonl")).unwrap();

        let result =
            scan_all_clients_with_env_strategy(home.to_str().unwrap(), &["gjc".to_string()], false);
        assert_eq!(result.get(ClientId::Gjc).len(), 2);
    }

    #[test]
    #[serial]
    fn test_gjc_discovery_home_fallback_when_env_disabled() {
        let previous = std::env::var("GJC_CODING_AGENT_DIR").ok();
        // Even with the env var set, use_env_roots=false must ignore it and
        // read only the home fallback.
        let other = TempDir::new().unwrap();
        unsafe {
            std::env::set_var(
                "GJC_CODING_AGENT_DIR",
                other.path().to_string_lossy().as_ref(),
            )
        };

        let dir = TempDir::new().unwrap();
        let home = dir.path();
        setup_mock_gjc_session(home, "slug", "a.jsonl");

        let result =
            scan_all_clients_with_env_strategy(home.to_str().unwrap(), &["gjc".to_string()], false);
        assert_eq!(result.get(ClientId::Gjc).len(), 1);

        restore_env("GJC_CODING_AGENT_DIR", previous);
    }

    #[test]
    #[serial]
    fn test_gjc_discovery_env_override() {
        let mut env = EnvGuard::capture(&[
            "GJC_CODING_AGENT_DIR",
            "GJC_CONFIG_DIR",
            "PI_CONFIG_DIR",
            "XDG_DATA_HOME",
            "TOKSCALE_EXTRA_DIRS",
        ]);
        env.remove("GJC_CONFIG_DIR");
        env.remove("PI_CONFIG_DIR");
        env.remove("XDG_DATA_HOME");
        env.remove("TOKSCALE_EXTRA_DIRS");

        let dir = TempDir::new().unwrap();
        let home = dir.path();
        // Override target lives OUTSIDE ~/.gjc to prove the override is read.
        let agent_dir = dir.path().join("custom-gjc-agent");
        let override_sessions = agent_dir.join("sessions").join("slug");
        fs::create_dir_all(&override_sessions).unwrap();
        File::create(override_sessions.join("o.jsonl")).unwrap();

        env.set("GJC_CODING_AGENT_DIR", &agent_dir);

        let result = scan_all_clients(home.to_str().unwrap(), &["gjc".to_string()]);
        assert!(result
            .get(ClientId::Gjc)
            .iter()
            .any(|p| p.to_string_lossy().contains("custom-gjc-agent")));
    }

    #[test]
    #[serial]
    fn test_gjc_discovery_multi_root_files_dedup_to_one() {
        // When GJC_CODING_AGENT_DIR points at the same on-disk location the
        // home fallback also resolves, the file must be counted ONCE.
        let mut env = EnvGuard::capture(&[
            "GJC_CODING_AGENT_DIR",
            "GJC_CONFIG_DIR",
            "PI_CONFIG_DIR",
            "XDG_DATA_HOME",
            "TOKSCALE_EXTRA_DIRS",
        ]);
        env.remove("GJC_CONFIG_DIR");
        env.remove("PI_CONFIG_DIR");
        env.remove("XDG_DATA_HOME");
        env.remove("TOKSCALE_EXTRA_DIRS");

        let dir = TempDir::new().unwrap();
        let home = dir.path();
        setup_mock_gjc_session(home, "slug", "dup.jsonl");

        // Point the env var at <home>/.gjc/agent so root (1) and root (4)
        // resolve to the same directory.
        let agent_dir = home.join(".gjc/agent");
        env.set("GJC_CODING_AGENT_DIR", &agent_dir);

        let result = scan_all_clients(home.to_str().unwrap(), &["gjc".to_string()]);
        assert_eq!(result.get(ClientId::Gjc).len(), 1);
    }

    // -----------------------------------------------------------------------
    // Adversarial discovery tests for the gjc block
    // -----------------------------------------------------------------------

    /// (a) GJC_CONFIG_DIR set → <config>/agent/sessions/<slug>/x.jsonl discovered.
    #[test]
    #[serial]
    fn test_gjc_discovery_gjc_config_dir() {
        let prev_agent = std::env::var("GJC_CODING_AGENT_DIR").ok();
        let prev_config = std::env::var("GJC_CONFIG_DIR").ok();
        let prev_pi = std::env::var("PI_CONFIG_DIR").ok();
        let prev_xdg = std::env::var("XDG_DATA_HOME").ok();

        // Clear all interfering env vars; we only want root (2) via GJC_CONFIG_DIR.
        unsafe {
            std::env::remove_var("GJC_CODING_AGENT_DIR");
            std::env::remove_var("PI_CONFIG_DIR");
            std::env::remove_var("XDG_DATA_HOME");
        }

        let home_dir = TempDir::new().unwrap();
        let config_dir = TempDir::new().unwrap();

        // Seed a file under the config-dir root.
        let sessions = config_dir.path().join("agent/sessions/my-slug");
        fs::create_dir_all(&sessions).unwrap();
        File::create(sessions.join("x.jsonl")).unwrap();

        unsafe {
            std::env::set_var(
                "GJC_CONFIG_DIR",
                config_dir.path().to_string_lossy().as_ref(),
            )
        };

        let result =
            scan_without_extra_dirs(home_dir.path().to_str().unwrap(), &["gjc".to_string()]);
        assert!(
            !result.get(ClientId::Gjc).is_empty(),
            "expected at least 1 file from GJC_CONFIG_DIR root, got {:?}",
            result.get(ClientId::Gjc)
        );
        assert!(
            result
                .get(ClientId::Gjc)
                .iter()
                .any(|p| p.to_string_lossy().contains("my-slug")),
            "discovered files should include the GJC_CONFIG_DIR session path"
        );

        restore_env("GJC_CODING_AGENT_DIR", prev_agent);
        restore_env("GJC_CONFIG_DIR", prev_config);
        restore_env("PI_CONFIG_DIR", prev_pi);
        restore_env("XDG_DATA_HOME", prev_xdg);
    }

    /// (b) PI_CONFIG_DIR set with GJC_CODING_AGENT_DIR and GJC_CONFIG_DIR unset →
    ///     <pi-config>/agent/sessions/<slug>/x.jsonl discovered.
    #[test]
    #[serial]
    fn test_gjc_discovery_pi_config_dir() {
        let prev_agent = std::env::var("GJC_CODING_AGENT_DIR").ok();
        let prev_config = std::env::var("GJC_CONFIG_DIR").ok();
        let prev_pi = std::env::var("PI_CONFIG_DIR").ok();
        let prev_xdg = std::env::var("XDG_DATA_HOME").ok();

        unsafe {
            std::env::remove_var("GJC_CODING_AGENT_DIR");
            std::env::remove_var("GJC_CONFIG_DIR");
            std::env::remove_var("XDG_DATA_HOME");
        }

        let home_dir = TempDir::new().unwrap();
        let pi_config = TempDir::new().unwrap();

        let sessions = pi_config.path().join("agent/sessions/pi-slug");
        fs::create_dir_all(&sessions).unwrap();
        File::create(sessions.join("x.jsonl")).unwrap();

        unsafe { std::env::set_var("PI_CONFIG_DIR", pi_config.path().to_string_lossy().as_ref()) };

        let result =
            scan_without_extra_dirs(home_dir.path().to_str().unwrap(), &["gjc".to_string()]);
        assert!(
            !result.get(ClientId::Gjc).is_empty(),
            "expected at least 1 file from PI_CONFIG_DIR root, got {:?}",
            result.get(ClientId::Gjc)
        );
        assert!(
            result
                .get(ClientId::Gjc)
                .iter()
                .any(|p| p.to_string_lossy().contains("pi-slug")),
            "discovered files should include the PI_CONFIG_DIR session path"
        );

        restore_env("GJC_CODING_AGENT_DIR", prev_agent);
        restore_env("GJC_CONFIG_DIR", prev_config);
        restore_env("PI_CONFIG_DIR", prev_pi);
        restore_env("XDG_DATA_HOME", prev_xdg);
    }

    /// (c) XDG_DATA_HOME redirect — flattened path <xdg>/gjc/sessions/<slug>/x.jsonl
    ///     is discovered (the `agent/` segment is NOT present).
    #[test]
    #[serial]
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn test_gjc_discovery_xdg_data_home_flattened() {
        let prev_agent = std::env::var("GJC_CODING_AGENT_DIR").ok();
        let prev_config = std::env::var("GJC_CONFIG_DIR").ok();
        let prev_pi = std::env::var("PI_CONFIG_DIR").ok();
        let prev_xdg = std::env::var("XDG_DATA_HOME").ok();

        unsafe {
            std::env::remove_var("GJC_CODING_AGENT_DIR");
            std::env::remove_var("GJC_CONFIG_DIR");
            std::env::remove_var("PI_CONFIG_DIR");
        }

        let home_dir = TempDir::new().unwrap();
        let xdg_data = TempDir::new().unwrap();

        // The XDG redirect flattens the `agent/` segment.
        let sessions = xdg_data.path().join("gjc/sessions/xdg-slug");
        fs::create_dir_all(&sessions).unwrap();
        File::create(sessions.join("x.jsonl")).unwrap();

        unsafe { std::env::set_var("XDG_DATA_HOME", xdg_data.path().to_string_lossy().as_ref()) };

        let result =
            scan_without_extra_dirs(home_dir.path().to_str().unwrap(), &["gjc".to_string()]);
        assert!(
            !result.get(ClientId::Gjc).is_empty(),
            "expected at least 1 file from XDG_DATA_HOME/gjc/sessions, got {:?}",
            result.get(ClientId::Gjc)
        );
        assert!(
            result
                .get(ClientId::Gjc)
                .iter()
                .any(|p| p.to_string_lossy().contains("xdg-slug")),
            "XDG redirect path must be discovered (flattened, no agent/ segment)"
        );

        restore_env("GJC_CODING_AGENT_DIR", prev_agent);
        restore_env("GJC_CONFIG_DIR", prev_config);
        restore_env("PI_CONFIG_DIR", prev_pi);
        restore_env("XDG_DATA_HOME", prev_xdg);
    }

    /// (d) Multi-root N4: home fallback file + XDG redirect file (DIFFERENT files,
    ///     different slugs) → count == 2.
    #[test]
    #[serial]
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn test_gjc_discovery_multi_root_home_and_xdg_both_counted() {
        let prev_agent = std::env::var("GJC_CODING_AGENT_DIR").ok();
        let prev_config = std::env::var("GJC_CONFIG_DIR").ok();
        let prev_pi = std::env::var("PI_CONFIG_DIR").ok();
        let prev_xdg = std::env::var("XDG_DATA_HOME").ok();

        unsafe {
            std::env::remove_var("GJC_CODING_AGENT_DIR");
            std::env::remove_var("GJC_CONFIG_DIR");
            std::env::remove_var("PI_CONFIG_DIR");
        }

        let home_dir = TempDir::new().unwrap();
        let xdg_data = TempDir::new().unwrap();

        // Home fallback file.
        setup_mock_gjc_session(home_dir.path(), "home-slug", "home.jsonl");

        // XDG redirect file (different slug → distinct on-disk path, no dedup).
        let xdg_sessions = xdg_data.path().join("gjc/sessions/xdg-slug");
        fs::create_dir_all(&xdg_sessions).unwrap();
        File::create(xdg_sessions.join("xdg.jsonl")).unwrap();

        unsafe { std::env::set_var("XDG_DATA_HOME", xdg_data.path().to_string_lossy().as_ref()) };

        let result =
            scan_without_extra_dirs(home_dir.path().to_str().unwrap(), &["gjc".to_string()]);
        assert_eq!(
            result.get(ClientId::Gjc).len(),
            2,
            "both roots must contribute; files should NOT be collapsed to 1 (N4 push-all, not first-match). got {:?}",
            result.get(ClientId::Gjc)
        );

        restore_env("GJC_CODING_AGENT_DIR", prev_agent);
        restore_env("GJC_CONFIG_DIR", prev_config);
        restore_env("PI_CONFIG_DIR", prev_pi);
        restore_env("XDG_DATA_HOME", prev_xdg);
    }

    /// (e) use_env_roots=false ignores GJC_CONFIG_DIR and XDG_DATA_HOME even when
    ///     set, reading only the home fallback.
    #[test]
    #[serial]
    fn test_gjc_discovery_use_env_roots_false_ignores_config_and_xdg() {
        let prev_agent = std::env::var("GJC_CODING_AGENT_DIR").ok();
        let prev_config = std::env::var("GJC_CONFIG_DIR").ok();
        let prev_pi = std::env::var("PI_CONFIG_DIR").ok();
        let prev_xdg = std::env::var("XDG_DATA_HOME").ok();

        let home_dir = TempDir::new().unwrap();
        let config_dir = TempDir::new().unwrap();
        let xdg_data = TempDir::new().unwrap();

        // Seed a home-fallback file.
        setup_mock_gjc_session(home_dir.path(), "home-slug", "home.jsonl");

        // Seed a GJC_CONFIG_DIR file — must be ignored.
        let config_sessions = config_dir.path().join("agent/sessions/cfg-slug");
        fs::create_dir_all(&config_sessions).unwrap();
        File::create(config_sessions.join("cfg.jsonl")).unwrap();

        // Seed an XDG file — must be ignored.
        let xdg_sessions = xdg_data.path().join("gjc/sessions/xdg-slug");
        fs::create_dir_all(&xdg_sessions).unwrap();
        File::create(xdg_sessions.join("xdg.jsonl")).unwrap();

        unsafe {
            std::env::remove_var("GJC_CODING_AGENT_DIR");
            std::env::set_var(
                "GJC_CONFIG_DIR",
                config_dir.path().to_string_lossy().as_ref(),
            );
            std::env::set_var("XDG_DATA_HOME", xdg_data.path().to_string_lossy().as_ref());
        }

        let result = scan_all_clients_with_env_strategy(
            home_dir.path().to_str().unwrap(),
            &["gjc".to_string()],
            false, // use_env_roots = false
        );

        assert_eq!(
            result.get(ClientId::Gjc).len(),
            1,
            "use_env_roots=false must suppress GJC_CONFIG_DIR and XDG_DATA_HOME, yielding only the home fallback. got {:?}",
            result.get(ClientId::Gjc)
        );
        assert!(
            result
                .get(ClientId::Gjc)
                .iter()
                .any(|p| p.to_string_lossy().contains("home-slug")),
            "the sole discovered file must be from the home fallback"
        );

        restore_env("GJC_CODING_AGENT_DIR", prev_agent);
        restore_env("GJC_CONFIG_DIR", prev_config);
        restore_env("PI_CONFIG_DIR", prev_pi);
        restore_env("XDG_DATA_HOME", prev_xdg);
    }

    /// (f) Nonexistent GJC_CODING_AGENT_DIR does not panic and yields only the
    ///     home fallback file.
    #[test]
    #[serial]
    fn test_gjc_discovery_nonexistent_agent_dir_no_panic() {
        let prev_agent = std::env::var("GJC_CODING_AGENT_DIR").ok();
        let prev_config = std::env::var("GJC_CONFIG_DIR").ok();
        let prev_pi = std::env::var("PI_CONFIG_DIR").ok();
        let prev_xdg = std::env::var("XDG_DATA_HOME").ok();

        let home_dir = TempDir::new().unwrap();

        // Point GJC_CODING_AGENT_DIR at a path that does not exist.
        unsafe {
            std::env::set_var(
                "GJC_CODING_AGENT_DIR",
                "/nonexistent/path/that/does/not/exist",
            );
            std::env::remove_var("GJC_CONFIG_DIR");
            std::env::remove_var("PI_CONFIG_DIR");
            std::env::remove_var("XDG_DATA_HOME");
        }

        // Seed a home-fallback file so there is something to discover.
        setup_mock_gjc_session(home_dir.path(), "slug", "a.jsonl");

        // Must not panic.
        let result =
            scan_without_extra_dirs(home_dir.path().to_str().unwrap(), &["gjc".to_string()]);

        assert_eq!(
            result.get(ClientId::Gjc).len(),
            1,
            "nonexistent GJC_CODING_AGENT_DIR should be silently skipped, home fallback must still be found. got {:?}",
            result.get(ClientId::Gjc)
        );

        restore_env("GJC_CODING_AGENT_DIR", prev_agent);
        restore_env("GJC_CONFIG_DIR", prev_config);
        restore_env("PI_CONFIG_DIR", prev_pi);
        restore_env("XDG_DATA_HOME", prev_xdg);
    }

    fn setup_mock_senpi_omo_child(project_dir: &Path) -> PathBuf {
        let child_session = project_dir
            .join(".omo/senpi-task/children/task-123/sessions/task-123")
            .join("child.jsonl");
        fs::create_dir_all(child_session.parent().unwrap()).unwrap();
        File::create(&child_session).unwrap();
        child_session.canonicalize().unwrap()
    }

    #[cfg(windows)]
    #[test]
    #[serial]
    fn test_senpi_omo_task_children_root_uses_native_separators() {
        let project_dir = TempDir::new().unwrap();
        let _env = senpi_test_env_guard();
        let _current_dir = CurrentDirGuard::set(project_dir.path());
        let enabled = HashSet::from([ClientId::Senpi]);

        let paths = built_in_extra_scan_paths_for("C:\\Users\\test", &enabled, true);
        let omo_root = paths
            .into_iter()
            .find_map(|(client_id, path)| (client_id == ClientId::Senpi).then_some(path))
            .expect("Senpi OmO child root must be registered");

        assert_eq!(
            omo_root,
            project_dir
                .path()
                .join(".omo")
                .join("senpi-task")
                .join("children")
        );
        assert!(
            !omo_root.to_string_lossy().contains('/'),
            "Windows scan root must not contain non-native separators: {}",
            omo_root.display()
        );
    }

    fn explicit_home_app_data_root(home: &Path) -> PathBuf {
        #[cfg(target_os = "windows")]
        {
            home.join("AppData").join("Roaming")
        }
        #[cfg(target_os = "macos")]
        {
            home.join("Library").join("Application Support")
        }
        #[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
        {
            home.join(".config")
        }
    }

    #[test]
    fn test_cherrystudio_dual_root_dedup_ignores_hostile_home_ancestor_names() {
        let temp = TempDir::new().unwrap();
        let home = temp.path().join("data-and-agents-ancestor/home");
        let app_data = explicit_home_app_data_root(&home);
        let v1_root = app_data.join("CherryStudio/.claude/projects");
        let v2_root = app_data.join("CherryStudio/Data/Agents/.claude/projects");
        let relative_session = Path::new("workspace/session.jsonl");
        let v1_session = v1_root.join(relative_session);
        let v2_session = v2_root.join(relative_session);
        let transcript = "{\"type\":\"assistant\"}\n";

        fs::create_dir_all(v1_session.parent().unwrap()).unwrap();
        fs::create_dir_all(v2_session.parent().unwrap()).unwrap();
        fs::write(&v1_session, transcript).unwrap();
        fs::write(&v2_session, transcript).unwrap();

        let result = scan_all_clients_with_env_strategy(
            home.to_str().unwrap(),
            &["cherrystudio".to_string()],
            false,
        );

        assert_eq!(
            result.get(ClientId::CherryStudio),
            &vec![v2_session],
            "the V2 copy must win and the V1 copy must not be counted when the --home path has arbitrary data/agents substrings"
        );
    }

    #[test]
    fn test_cherrystudio_dual_root_dedup_prefers_v2() {
        let files = vec![
            (
                false,
                "ws/session-a.jsonl".to_string(),
                PathBuf::from("v1/ws/session-a.jsonl"),
            ),
            (
                true,
                "ws/session-a.jsonl".to_string(),
                PathBuf::from("v2/ws/session-a.jsonl"),
            ),
            (
                true,
                "ws/session-b.jsonl".to_string(),
                PathBuf::from("v2/ws/session-b.jsonl"),
            ),
            (
                false,
                "ws/session-c.jsonl".to_string(),
                PathBuf::from("v1/ws/session-c.jsonl"),
            ),
        ];
        let out = dedupe_cherrystudio_transcripts(files);
        assert_eq!(out.len(), 3, "same-name session collapses to the V2 copy");
        assert!(out.contains(&PathBuf::from("v2/ws/session-a.jsonl")));
        assert!(!out.contains(&PathBuf::from("v1/ws/session-a.jsonl")));
        assert!(out.contains(&PathBuf::from("v2/ws/session-b.jsonl")));
        assert!(out.contains(&PathBuf::from("v1/ws/session-c.jsonl")));
    }

    #[test]
    fn test_cherrystudio_dual_root_dedup_keeps_v2_only_files() {
        let files = vec![(
            true,
            "ws/session-x.jsonl".to_string(),
            PathBuf::from("v2/ws/session-x.jsonl"),
        )];
        let out = dedupe_cherrystudio_transcripts(files);
        assert_eq!(out, vec![PathBuf::from("v2/ws/session-x.jsonl")]);
    }

    #[test]
    fn test_cherrystudio_dual_root_dedup_empty_input() {
        let out = dedupe_cherrystudio_transcripts(Vec::new());
        assert!(out.is_empty());
    }

    #[test]
    #[serial]
    fn built_in_paths_include_home_omo_children() {
        let home_dir = TempDir::new().unwrap();
        let other_dir = TempDir::new().unwrap();
        let child_session = setup_mock_senpi_omo_child(home_dir.path());
        let _env = senpi_test_env_guard();
        let _current_dir = CurrentDirGuard::set(other_dir.path());

        let result =
            scan_without_extra_dirs(home_dir.path().to_str().unwrap(), &["senpi".to_string()]);

        let files = result.get(ClientId::Senpi);
        assert_eq!(
            files.len(),
            1,
            "home-directory OmO child sessions must be auto-discovered"
        );
        assert_eq!(files[0].canonicalize().unwrap(), child_session);
    }

    #[test]
    #[serial]
    fn home_omo_children_are_discovered_when_env_roots_disabled() {
        let home_dir = TempDir::new().unwrap();
        let project_dir = TempDir::new().unwrap();
        let child_session = setup_mock_senpi_omo_child(home_dir.path());
        let project_children = project_dir.path().join(".omo/senpi-task/children");
        let redirected_agent = TempDir::new().unwrap();
        let mut env = senpi_test_env_guard();
        env.set("SENPI_CODING_AGENT_DIR", redirected_agent.path());
        env.set("SENPI_CODING_AGENT_SESSION_DIR", &project_children);
        let _current_dir = CurrentDirGuard::set(project_dir.path());

        let result = scan_all_clients_with_env_strategy(
            home_dir.path().to_str().unwrap(),
            &["senpi".to_string()],
            false,
        );

        let files = result.get(ClientId::Senpi);
        assert_eq!(
            files.len(),
            1,
            "an explicit home must discover its OmO children without using environment roots"
        );
        assert_eq!(files[0].canonicalize().unwrap(), child_session);
    }

    #[test]
    #[serial]
    fn home_omo_children_are_deduplicated_with_env_override() {
        let home_dir = TempDir::new().unwrap();
        let other_dir = TempDir::new().unwrap();
        let child_session = setup_mock_senpi_omo_child(home_dir.path());
        let children_dir = home_dir.path().join(".omo/senpi-task/children");
        let mut env = senpi_test_env_guard();
        env.set("SENPI_CODING_AGENT_SESSION_DIR", &children_dir);
        let _current_dir = CurrentDirGuard::set(other_dir.path());
        let enabled = HashSet::from([ClientId::Senpi]);

        let matching_roots =
            built_in_extra_scan_paths_for(home_dir.path().to_str().unwrap(), &enabled, true)
                .into_iter()
                .filter(|(client_id, path)| *client_id == ClientId::Senpi && path == &children_dir)
                .count();
        assert_eq!(
            matching_roots, 2,
            "home discovery and the explicit override must both register the child root"
        );

        let result =
            scan_without_extra_dirs(home_dir.path().to_str().unwrap(), &["senpi".to_string()]);
        let files = result.get(ClientId::Senpi);
        assert_eq!(
            files.len(),
            1,
            "overlapping home and environment roots must not duplicate child usage"
        );
        assert_eq!(files[0].canonicalize().unwrap(), child_session);
    }

    #[test]
    #[serial]
    fn test_senpi_discovers_omo_task_children_in_current_project() {
        let home_dir = TempDir::new().unwrap();
        let project_dir = TempDir::new().unwrap();
        let child_session = setup_mock_senpi_omo_child(project_dir.path());
        let _env = senpi_test_env_guard();
        let _current_dir = CurrentDirGuard::set(project_dir.path());

        let result =
            scan_without_extra_dirs(home_dir.path().to_str().unwrap(), &["senpi".to_string()]);

        let files = result.get(ClientId::Senpi);
        assert_eq!(
            files.len(),
            1,
            "current-project OmO child sessions must be auto-discovered"
        );
        assert_eq!(files[0].canonicalize().unwrap(), child_session);
    }

    #[test]
    #[serial]
    fn test_senpi_honors_independent_coding_agent_session_dir() {
        let home_dir = TempDir::new().unwrap();
        let project_dir = TempDir::new().unwrap();
        let child_session = setup_mock_senpi_omo_child(project_dir.path());
        let redirected_sessions = TempDir::new().unwrap();
        let redirected_session = redirected_sessions.path().join("redirected.jsonl");
        File::create(&redirected_session).unwrap();
        let mut env = senpi_test_env_guard();
        env.set("SENPI_CODING_AGENT_SESSION_DIR", redirected_sessions.path());
        let _current_dir = CurrentDirGuard::set(project_dir.path());

        let result =
            scan_without_extra_dirs(home_dir.path().to_str().unwrap(), &["senpi".to_string()]);

        let canonical_files: HashSet<PathBuf> = result
            .get(ClientId::Senpi)
            .iter()
            .map(|path| path.canonicalize().unwrap())
            .collect();
        assert_eq!(canonical_files.len(), 2);
        assert!(canonical_files.contains(&child_session));
        assert!(canonical_files.contains(&redirected_session.canonicalize().unwrap()));
    }

    #[test]
    #[serial]
    fn test_senpi_overlapping_session_roots_return_each_file_once() {
        let home_dir = TempDir::new().unwrap();
        let project_dir = TempDir::new().unwrap();
        let child_session = setup_mock_senpi_omo_child(project_dir.path());
        let children_dir = project_dir.path().join(".omo/senpi-task/children");
        let task_dir = children_dir.join("task-123");
        let exact_session_dir = task_dir.join("sessions/task-123");
        let mut env = senpi_test_env_guard();
        let _current_dir = CurrentDirGuard::set(project_dir.path());

        for env_root in [
            project_dir.path(),
            children_dir.as_path(),
            task_dir.as_path(),
            exact_session_dir.as_path(),
            child_session.as_path(),
        ] {
            env.set("SENPI_CODING_AGENT_SESSION_DIR", env_root);
            let result =
                scan_without_extra_dirs(home_dir.path().to_str().unwrap(), &["senpi".to_string()]);
            let files = result.get(ClientId::Senpi);
            assert_eq!(
                files.len(),
                1,
                "overlapping env root {} must not duplicate the child session",
                env_root.display()
            );
            assert_eq!(files[0].canonicalize().unwrap(), child_session);
        }
    }

    #[cfg(unix)]
    #[test]
    #[serial]
    fn test_senpi_symlinked_overlapping_session_root_returns_each_file_once() {
        use std::os::unix::fs::symlink;

        let home_dir = TempDir::new().unwrap();
        let project_dir = TempDir::new().unwrap();
        let child_session = setup_mock_senpi_omo_child(project_dir.path());
        let symlink_root = project_dir.path().join("redirected-sessions");
        symlink(
            project_dir.path().join(".omo/senpi-task/children"),
            &symlink_root,
        )
        .unwrap();
        let mut env = senpi_test_env_guard();
        env.set("SENPI_CODING_AGENT_SESSION_DIR", &symlink_root);
        let _current_dir = CurrentDirGuard::set(project_dir.path());

        let result =
            scan_without_extra_dirs(home_dir.path().to_str().unwrap(), &["senpi".to_string()]);

        let files = result.get(ClientId::Senpi);
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].canonicalize().unwrap(), child_session);
    }

    fn write_senpi_global_session(
        home_dir: &Path,
        project_key: &str,
        file_name: &str,
        cwd: &Path,
    ) -> PathBuf {
        let dir = home_dir
            .join(".senpi")
            .join("agent")
            .join("sessions")
            .join(project_key);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join(file_name);
        fs::write(
            &path,
            format!(
                "{{\"type\":\"session\",\"version\":3,\"id\":\"test\",\"timestamp\":\"2026-08-31T00:00:00.000Z\",\"cwd\":{}}}\n",
                json_path_literal(cwd)
            ),
        )
        .unwrap();
        path
    }

    #[test]
    #[serial]
    fn test_senpi_discovers_omo_task_children_across_projects_via_global_sessions() {
        let home_dir = TempDir::new().unwrap();
        let project_dir = TempDir::new().unwrap();
        let elsewhere = TempDir::new().unwrap();
        let child_session = setup_mock_senpi_omo_child(project_dir.path());
        let global_session = write_senpi_global_session(
            home_dir.path(),
            "--project--",
            "2026-08-31T00-00-00-000Z_global.jsonl",
            project_dir.path(),
        );
        let _env = senpi_test_env_guard();
        let _current_dir = CurrentDirGuard::set(elsewhere.path());

        let result =
            scan_without_extra_dirs(home_dir.path().to_str().unwrap(), &["senpi".to_string()]);

        let canonical_files: HashSet<PathBuf> = result
            .get(ClientId::Senpi)
            .iter()
            .map(|path| path.canonicalize().unwrap())
            .collect();
        assert!(
            canonical_files.contains(&child_session),
            "OmO child sessions of other projects must be discovered via the global sessions tree"
        );
        assert!(canonical_files.contains(&global_session.canonicalize().unwrap()));
        assert_eq!(canonical_files.len(), 2);
    }

    fn write_omo_agent_session(
        home_dir: &Path,
        project_key: &str,
        file_name: &str,
        cwd: &Path,
    ) -> PathBuf {
        let dir = home_dir
            .join(".omo")
            .join("agent")
            .join("sessions")
            .join(project_key);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join(file_name);
        fs::write(
            &path,
            format!(
                "{{\"type\":\"session\",\"version\":3,\"id\":\"test\",\"timestamp\":\"2026-08-31T00:00:00.000Z\",\"cwd\":{}}}\n",
                json_path_literal(cwd)
            ),
        )
        .unwrap();
        path
    }

    #[test]
    #[serial]
    fn test_senpi_discovers_omo_agent_sessions_and_task_children_by_default() {
        let home_dir = TempDir::new().unwrap();
        let project_dir = TempDir::new().unwrap();
        let elsewhere = TempDir::new().unwrap();
        let child_session = setup_mock_senpi_omo_child(project_dir.path());
        let omo_session = write_omo_agent_session(
            home_dir.path(),
            "--project--",
            "2026-08-31T00-00-00-000Z_omo.jsonl",
            project_dir.path(),
        );
        let _env = senpi_test_env_guard();
        let _current_dir = CurrentDirGuard::set(elsewhere.path());

        let result =
            scan_without_extra_dirs(home_dir.path().to_str().unwrap(), &["senpi".to_string()]);

        let canonical_files: HashSet<PathBuf> = result
            .get(ClientId::Senpi)
            .iter()
            .map(|path| path.canonicalize().unwrap())
            .collect();
        assert!(
            canonical_files.contains(&child_session),
            "OmO child sessions must be discovered from ~/.omo/agent/sessions by default"
        );
        assert!(
            canonical_files.contains(&omo_session.canonicalize().unwrap()),
            "Main sessions in ~/.omo/agent/sessions must be discovered by default"
        );
        assert_eq!(canonical_files.len(), 2);
    }

    #[test]
    #[serial]
    fn test_senpi_discovers_omo_home_agent_project_children_and_memory_transcripts() {
        let home_dir = TempDir::new().unwrap();
        let elsewhere = TempDir::new().unwrap();
        let omo = home_dir.path().join(".omo");
        let project_child = omo
            .join("agent/projects/myproj-1a2b3c/senpi-task/children/st_1/sessions/st_1")
            .join("2026-10-30T00-00-00-000Z_st_1.jsonl");
        let memory_transcript =
            omo.join("memory/agents/explorer/runtime/transcripts/0b7c/transcript.jsonl");
        let unrelated = omo
            .join("agent/projects/myproj-1a2b3c/other")
            .join("notes.jsonl");
        for path in [&project_child, &memory_transcript, &unrelated] {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            File::create(path).unwrap();
        }
        let _env = senpi_test_env_guard();
        let _current_dir = CurrentDirGuard::set(elsewhere.path());

        let result =
            scan_without_extra_dirs(home_dir.path().to_str().unwrap(), &["senpi".to_string()]);

        let canonical_files: HashSet<PathBuf> = result
            .get(ClientId::Senpi)
            .iter()
            .map(|path| path.canonicalize().unwrap())
            .collect();
        assert_eq!(
            canonical_files,
            HashSet::from([
                project_child.canonicalize().unwrap(),
                memory_transcript.canonicalize().unwrap(),
            ]),
            "home-agent project task children and memory transcripts must be scanned by default"
        );
    }

    #[test]
    #[serial]
    fn test_senpi_extra_scan_paths_discovers_task_children() {
        let home_dir = TempDir::new().unwrap();
        let project_dir = TempDir::new().unwrap();
        let custom_dir = TempDir::new().unwrap();
        let elsewhere = TempDir::new().unwrap();
        let child_session = setup_mock_senpi_omo_child(project_dir.path());
        let custom_session_dir = custom_dir.path().join("custom_sessions");
        let project_session_dir = custom_session_dir.join("--project--");
        fs::create_dir_all(&project_session_dir).unwrap();
        let main_session = project_session_dir.join("main.jsonl");
        fs::write(
            &main_session,
            format!(
                "{{\"type\":\"session\",\"version\":3,\"id\":\"test\",\"timestamp\":\"2026-08-31T00:00:00.000Z\",\"cwd\":{}}}\n",
                json_path_literal(project_dir.path())
            ),
        )
        .unwrap();

        let _env = senpi_test_env_guard();
        let _current_dir = CurrentDirGuard::set(elsewhere.path());

        let mut settings = ScannerSettings::default();
        settings
            .extra_scan_paths
            .insert("senpi".to_string(), vec![custom_session_dir]);

        let result = scan_all_clients_with_scanner_settings(
            home_dir.path().to_str().unwrap(),
            &["senpi".to_string()],
            true,
            &settings,
        );

        let canonical_files: HashSet<PathBuf> = result
            .get(ClientId::Senpi)
            .iter()
            .map(|path| path.canonicalize().unwrap())
            .collect();
        assert!(
            canonical_files.contains(&child_session),
            "OmO child sessions must be discovered from extra_scan_paths.senpi"
        );
        assert!(
            canonical_files.contains(&main_session.canonicalize().unwrap()),
            "Main sessions in extra_scan_paths.senpi must be scanned"
        );
        assert_eq!(canonical_files.len(), 2);
    }

    #[test]
    #[serial]
    fn test_senpi_ignores_omo_environment_overrides() {
        // Relocated OmO directories are a persisted setting
        // (`scanner.extraScanPaths.senpi`), not an environment variable, so
        // these variables must not add or move any scan root.
        let home_dir = TempDir::new().unwrap();
        let project_dir = TempDir::new().unwrap();
        let elsewhere = TempDir::new().unwrap();
        let child_session = setup_mock_senpi_omo_child(project_dir.path());
        let omo_session = write_omo_agent_session(
            home_dir.path(),
            "--project--",
            "2026-08-31T00-00-00-000Z_omo.jsonl",
            project_dir.path(),
        );
        let redirected_sessions = TempDir::new().unwrap();
        File::create(redirected_sessions.path().join("redirected.jsonl")).unwrap();
        let redirected_agent = TempDir::new().unwrap();
        let redirected_agent_session = redirected_agent
            .path()
            .join("sessions")
            .join("--elsewhere--")
            .join("redirected.jsonl");
        fs::create_dir_all(redirected_agent_session.parent().unwrap()).unwrap();
        File::create(&redirected_agent_session).unwrap();
        let mut env = senpi_test_env_guard();
        env.set("OMO_CODING_AGENT_SESSION_DIR", redirected_sessions.path());
        env.set("OMO_CODING_AGENT_DIR", redirected_agent.path());
        let _current_dir = CurrentDirGuard::set(elsewhere.path());

        let result =
            scan_without_extra_dirs(home_dir.path().to_str().unwrap(), &["senpi".to_string()]);

        let canonical_files: HashSet<PathBuf> = result
            .get(ClientId::Senpi)
            .iter()
            .map(|path| path.canonicalize().unwrap())
            .collect();
        assert_eq!(
            canonical_files,
            HashSet::from([child_session, omo_session.canonicalize().unwrap()]),
            "only the built-in ~/.omo/agent/sessions tree and its task children are scanned"
        );
    }

    #[test]
    #[serial]
    fn test_senpi_extra_scan_paths_accepts_an_omo_agent_dir() {
        // `scanner.extraScanPaths.senpi` replaces the removed OmO environment
        // overrides: pointing it at a relocated agent dir (the parent of
        // `sessions/`) must find the main transcripts and their task children.
        let home_dir = TempDir::new().unwrap();
        let project_dir = TempDir::new().unwrap();
        let custom_agent = TempDir::new().unwrap();
        let elsewhere = TempDir::new().unwrap();
        let child_session = setup_mock_senpi_omo_child(project_dir.path());
        let custom_session = custom_agent
            .path()
            .join("sessions")
            .join("--project--")
            .join("2026-08-31T00-00-00-000Z_omo.jsonl");
        fs::create_dir_all(custom_session.parent().unwrap()).unwrap();
        fs::write(
            &custom_session,
            format!(
                "{{\"type\":\"session\",\"version\":3,\"id\":\"test\",\"timestamp\":\"2026-08-31T00:00:00.000Z\",\"cwd\":{}}}\n",
                json_path_literal(project_dir.path())
            ),
        )
        .unwrap();

        let _env = senpi_test_env_guard();
        let _current_dir = CurrentDirGuard::set(elsewhere.path());

        let mut settings = ScannerSettings::default();
        settings
            .extra_scan_paths
            .insert("senpi".to_string(), vec![custom_agent.path().to_path_buf()]);

        let result = scan_all_clients_with_scanner_settings(
            home_dir.path().to_str().unwrap(),
            &["senpi".to_string()],
            true,
            &settings,
        );

        let canonical_files: HashSet<PathBuf> = result
            .get(ClientId::Senpi)
            .iter()
            .map(|path| path.canonicalize().unwrap())
            .collect();
        assert!(canonical_files.contains(&child_session));
        assert!(canonical_files.contains(&custom_session.canonicalize().unwrap()));
        assert_eq!(canonical_files.len(), 2);
    }

    #[test]
    #[serial]
    fn test_senpi_global_sessions_ignore_projects_without_children() {
        let home_dir = TempDir::new().unwrap();
        let bare_project = TempDir::new().unwrap();
        let elsewhere = TempDir::new().unwrap();
        let global_session = write_senpi_global_session(
            home_dir.path(),
            "--bare--",
            "2026-08-31T00-00-00-000Z_bare.jsonl",
            bare_project.path(),
        );
        let _env = senpi_test_env_guard();
        let _current_dir = CurrentDirGuard::set(elsewhere.path());

        let result =
            scan_without_extra_dirs(home_dir.path().to_str().unwrap(), &["senpi".to_string()]);

        let files = result.get(ClientId::Senpi);
        assert_eq!(
            files.len(),
            1,
            "a project without .omo/senpi-task/children must contribute no extra root"
        );
        assert_eq!(
            files[0].canonicalize().unwrap(),
            global_session.canonicalize().unwrap()
        );
    }

    #[test]
    #[serial]
    fn test_senpi_global_discovery_overlapping_cwd_root_returns_each_file_once() {
        let home_dir = TempDir::new().unwrap();
        let project_dir = TempDir::new().unwrap();
        let child_session = setup_mock_senpi_omo_child(project_dir.path());
        let global_session = write_senpi_global_session(
            home_dir.path(),
            "--project--",
            "2026-08-31T00-00-00-000Z_global.jsonl",
            project_dir.path(),
        );
        let _env = senpi_test_env_guard();
        let _current_dir = CurrentDirGuard::set(project_dir.path());

        let result =
            scan_without_extra_dirs(home_dir.path().to_str().unwrap(), &["senpi".to_string()]);

        let files = result.get(ClientId::Senpi);
        assert_eq!(
            files.len(),
            2,
            "cwd-derived and globally-discovered children roots must dedup to one copy per file"
        );
        let canonical_files: HashSet<PathBuf> = files
            .iter()
            .map(|path| path.canonicalize().unwrap())
            .collect();
        assert!(canonical_files.contains(&child_session));
        assert!(canonical_files.contains(&global_session.canonicalize().unwrap()));
    }

    #[test]
    #[serial]
    fn test_senpi_global_discovery_registers_every_project_sharing_one_session_dir() {
        // Two projects whose paths encode to the same lossy directory name keep
        // their transcripts side by side in one `sessions/<encoded-cwd>`
        // directory. Both must contribute their OmO children root — discovering
        // only the newest is the cross-project omission this feature fixes.
        let home_dir = TempDir::new().unwrap();
        let older_project = TempDir::new().unwrap();
        let newer_project = TempDir::new().unwrap();
        let elsewhere = TempDir::new().unwrap();
        let older_child = setup_mock_senpi_omo_child(older_project.path());
        let newer_child = setup_mock_senpi_omo_child(newer_project.path());
        let older_session = write_senpi_global_session(
            home_dir.path(),
            "--collided--",
            "2026-01-01T00-00-00-000Z_older.jsonl",
            older_project.path(),
        );
        let newer_session = write_senpi_global_session(
            home_dir.path(),
            "--collided--",
            "2026-08-31T00-00-00-000Z_newer.jsonl",
            newer_project.path(),
        );
        let _env = senpi_test_env_guard();
        let _current_dir = CurrentDirGuard::set(elsewhere.path());

        let result =
            scan_without_extra_dirs(home_dir.path().to_str().unwrap(), &["senpi".to_string()]);

        let canonical_files: HashSet<PathBuf> = result
            .get(ClientId::Senpi)
            .iter()
            .map(|path| path.canonicalize().unwrap())
            .collect();
        assert!(
            canonical_files.contains(&older_child),
            "the older project sharing the encoded directory must still be discovered"
        );
        assert!(canonical_files.contains(&newer_child));
        assert!(canonical_files.contains(&older_session.canonicalize().unwrap()));
        assert!(canonical_files.contains(&newer_session.canonicalize().unwrap()));
        assert_eq!(canonical_files.len(), 4);
    }

    #[test]
    fn test_senpi_project_cwd_probe_skips_headerless_transcripts() {
        let sessions = TempDir::new().unwrap();
        let project_dir = sessions.path().join("--proj--");
        fs::create_dir_all(&project_dir).unwrap();
        fs::write(
            project_dir.join("2026-03-01T00-00-00-000Z_c.jsonl"),
            "{not json",
        )
        .unwrap();
        fs::write(
            project_dir.join("2026-02-01T00-00-00-000Z_b.jsonl"),
            "{\"type\":\"model_change\",\"id\":\"x\"}\n",
        )
        .unwrap();
        fs::write(
            project_dir.join("2026-01-01T00-00-00-000Z_a.jsonl"),
            "{\"type\":\"session\",\"cwd\":\"/tmp/real-project\"}\n",
        )
        .unwrap();

        assert_eq!(
            senpi_project_cwds_from_session_dir(&project_dir),
            vec![PathBuf::from("/tmp/real-project")]
        );
    }

    #[test]
    fn test_senpi_project_cwd_probe_reads_every_header_in_a_large_directory() {
        // Neither end of the history may be privileged: a project that stopped
        // writing lives among the oldest transcripts, and the one that took the
        // shared directory over lives among the newest.
        let sessions = TempDir::new().unwrap();
        let project_dir = sessions.path().join("--proj--");
        fs::create_dir_all(&project_dir).unwrap();
        fs::write(
            project_dir.join("2026-01-01T00-00-00-000Z_oldest.jsonl"),
            "{\"type\":\"session\",\"cwd\":\"/tmp/dormant-project\"}\n",
        )
        .unwrap();
        for index in 0..200 {
            fs::write(
                project_dir.join(format!("2026-02-01T00-00-00-000Z_filler-{index:04}.jsonl")),
                "{not json",
            )
            .unwrap();
        }
        fs::write(
            project_dir.join("2026-03-01T00-00-00-000Z_newest.jsonl"),
            "{\"type\":\"session\",\"cwd\":\"/tmp/active-project\"}\n",
        )
        .unwrap();

        assert_eq!(
            senpi_project_cwds_from_session_dir(&project_dir)
                .into_iter()
                .collect::<HashSet<_>>(),
            HashSet::from([
                PathBuf::from("/tmp/active-project"),
                PathBuf::from("/tmp/dormant-project"),
            ]),
            "both ends of a large directory must be read"
        );
    }

    #[test]
    fn test_senpi_project_cwd_probe_finds_a_header_buried_between_the_ends() {
        // The regression that a windowed probe reintroduces: a project whose
        // only transcript sits in the middle of a busy shared directory must
        // still contribute its OmO children root.
        let sessions = TempDir::new().unwrap();
        let project_dir = sessions.path().join("--proj--");
        fs::create_dir_all(&project_dir).unwrap();
        for index in 0..100 {
            fs::write(
                project_dir.join(format!("2026-01-01T00-00-00-000Z_old-{index:04}.jsonl")),
                "{not json",
            )
            .unwrap();
        }
        fs::write(
            project_dir.join("2026-02-01T00-00-00-000Z_buried.jsonl"),
            "{\"type\":\"session\",\"cwd\":\"/tmp/buried-project\"}\n",
        )
        .unwrap();
        for index in 0..100 {
            fs::write(
                project_dir.join(format!("2026-03-01T00-00-00-000Z_new-{index:04}.jsonl")),
                "{not json",
            )
            .unwrap();
        }

        assert_eq!(
            senpi_project_cwds_from_session_dir(&project_dir),
            vec![PathBuf::from("/tmp/buried-project")],
            "a header between the ends of the directory must not be skipped"
        );
    }

    #[test]
    fn test_senpi_project_cwd_probe_collects_every_colliding_project() {
        // `/tmp/a/b-c` and `/tmp/a/b/c` both encode to `--tmp-a-b-c--`, so their
        // transcripts share one session directory. Every distinct `cwd` must
        // survive the probe, not just the newest project's.
        let sessions = TempDir::new().unwrap();
        let project_dir = sessions.path().join("--tmp-a-b-c--");
        fs::create_dir_all(&project_dir).unwrap();
        fs::write(
            project_dir.join("2026-01-01T00-00-00-000Z_older.jsonl"),
            "{\"type\":\"session\",\"cwd\":\"/tmp/a/b-c\"}\n",
        )
        .unwrap();
        fs::write(
            project_dir.join("2026-02-01T00-00-00-000Z_newer.jsonl"),
            "{\"type\":\"session\",\"cwd\":\"/tmp/a/b/c\"}\n",
        )
        .unwrap();
        // A second transcript of the newest project must not produce a duplicate.
        fs::write(
            project_dir.join("2026-03-01T00-00-00-000Z_newest.jsonl"),
            "{\"type\":\"session\",\"cwd\":\"/tmp/a/b/c\"}\n",
        )
        .unwrap();

        assert_eq!(
            senpi_project_cwds_from_session_dir(&project_dir)
                .into_iter()
                .collect::<HashSet<_>>(),
            HashSet::from([PathBuf::from("/tmp/a/b/c"), PathBuf::from("/tmp/a/b-c")]),
            "every distinct header cwd must be collected, without duplicates"
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_senpi_project_cwd_probe_follows_symlinked_transcripts() {
        use std::os::unix::fs::symlink;

        // `scan_directory` counts symlinked transcripts, so skipping them here
        // would hide their project's OmO children from a tree the scanner reads.
        let sessions = TempDir::new().unwrap();
        let real = sessions.path().join("real-transcript.jsonl");
        fs::write(
            &real,
            "{\"type\":\"session\",\"cwd\":\"/tmp/linked-project\"}\n",
        )
        .unwrap();
        let project_dir = sessions.path().join("--proj--");
        fs::create_dir_all(&project_dir).unwrap();
        symlink(
            &real,
            project_dir.join("2026-01-01T00-00-00-000Z_link.jsonl"),
        )
        .unwrap();

        assert_eq!(
            senpi_project_cwds_from_session_dir(&project_dir),
            vec![PathBuf::from("/tmp/linked-project")]
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_discover_senpi_omo_children_roots_follows_symlinked_project_dirs() {
        use std::os::unix::fs::symlink;

        let temp = TempDir::new().unwrap();
        let project = temp.path().join("project");
        let children = project.join(".omo").join("senpi-task").join("children");
        fs::create_dir_all(&children).unwrap();
        let real_session_dir = temp.path().join("real-sessions").join("--project--");
        fs::create_dir_all(&real_session_dir).unwrap();
        fs::write(
            real_session_dir.join("2026-01-01T00-00-00-000Z_a.jsonl"),
            format!(
                "{{\"type\":\"session\",\"cwd\":{}}}\n",
                json_path_literal(&project)
            ),
        )
        .unwrap();
        let sessions_root = temp.path().join("sessions");
        fs::create_dir_all(&sessions_root).unwrap();
        symlink(&real_session_dir, sessions_root.join("--project--")).unwrap();

        assert_eq!(
            discover_senpi_omo_children_roots(&sessions_root, None),
            vec![children]
        );
    }

    /// An absolute path the host platform agrees is absolute. A Unix-style
    /// `/srv/...` is drive-relative on Windows, so `Path::is_absolute` rejects
    /// it there and the probe would correctly refuse to use it.
    fn absolute_state_dir(name: &str) -> PathBuf {
        if cfg!(windows) {
            PathBuf::from(format!(r"C:\{name}"))
        } else {
            PathBuf::from(format!("/{name}"))
        }
    }

    #[test]
    fn test_omo_task_state_reads_jsonc_with_comments() {
        let temp = TempDir::new().unwrap();
        let omo_dir = temp.path().join(".omo");
        fs::create_dir_all(&omo_dir).unwrap();
        let state_dir = absolute_state_dir("srv-omo-state");
        fs::write(
            omo_dir.join("omo.jsonc"),
            format!(
                "{{\n  // OmO config\n  \"task\": {{\n    \"state_dir\": {},\n  }},\n}}\n",
                json_path_literal(&state_dir)
            ),
        )
        .unwrap();

        assert_eq!(omo_task_state(&omo_dir), OmoTaskState::StateDir(state_dir));
    }

    #[test]
    fn test_omo_task_state_falls_back_to_omo_json() {
        let temp = TempDir::new().unwrap();
        let omo_dir = temp.path().join(".omo");
        fs::create_dir_all(&omo_dir).unwrap();
        let state_dir = absolute_state_dir("srv-legacy");
        fs::write(
            omo_dir.join("omo.json"),
            format!(
                "{{\"task\":{{\"state_dir\":{}}}}}",
                json_path_literal(&state_dir)
            ),
        )
        .unwrap();

        assert_eq!(omo_task_state(&omo_dir), OmoTaskState::StateDir(state_dir));
    }

    #[test]
    fn test_omo_task_state_separates_an_unset_layer_from_an_overriding_one() {
        let temp = TempDir::new().unwrap();
        let omo_dir = temp.path().join(".omo");
        fs::create_dir_all(&omo_dir).unwrap();

        // A `task` block still replaces the layer above even when its
        // `state_dir` is unusable, so these must not fall through.
        fs::write(
            omo_dir.join("omo.jsonc"),
            "{\"task\":{\"state_dir\":\"relative/state\"}}",
        )
        .unwrap();
        assert_eq!(omo_task_state(&omo_dir), OmoTaskState::DefaultLayout);

        fs::write(omo_dir.join("omo.jsonc"), "{\"task\":{}}").unwrap();
        assert_eq!(omo_task_state(&omo_dir), OmoTaskState::DefaultLayout);

        // No `task` block, an unparseable file, and no file at all all leave
        // the decision to the layer above.
        fs::write(omo_dir.join("omo.jsonc"), "{\"agents\":{}}").unwrap();
        assert_eq!(omo_task_state(&omo_dir), OmoTaskState::Unset);

        fs::write(omo_dir.join("omo.jsonc"), "{ not json").unwrap();
        assert_eq!(omo_task_state(&omo_dir), OmoTaskState::Unset);

        assert_eq!(
            omo_task_state(&temp.path().join("missing")),
            OmoTaskState::Unset
        );
    }

    #[test]
    fn test_senpi_omo_children_root_does_not_inherit_user_state_after_a_project_override() {
        let temp = TempDir::new().unwrap();
        let omo_dir = temp.path().join(".omo");
        fs::create_dir_all(&omo_dir).unwrap();
        let user_state = absolute_state_dir("srv-user-state");

        for config in [
            "{\"task\":{\"state_dir\":\"relative/state\"}}",
            "{\"task\":{}}",
        ] {
            fs::write(omo_dir.join("omo.jsonc"), config).unwrap();
            assert_eq!(
                senpi_omo_children_root(temp.path(), Some(&user_state)),
                temp.path().join(".omo").join("senpi-task").join("children"),
                "a project `task` block replaces the user layer even without a usable state_dir: {config}"
            );
        }
    }

    #[test]
    fn test_senpi_omo_children_root_defaults_to_the_project_layout() {
        let temp = TempDir::new().unwrap();

        assert_eq!(
            senpi_omo_children_root(temp.path(), None),
            temp.path().join(".omo").join("senpi-task").join("children"),
            "an unconfigured project keeps OmO's default state dir"
        );
    }

    #[test]
    fn test_senpi_omo_children_root_prefers_project_config_over_user_layer() {
        let temp = TempDir::new().unwrap();
        let omo_dir = temp.path().join(".omo");
        fs::create_dir_all(&omo_dir).unwrap();
        let project_state = absolute_state_dir("srv-project-state");
        let user_state = absolute_state_dir("srv-user-state");
        fs::write(
            omo_dir.join("omo.jsonc"),
            format!(
                "{{\"task\":{{\"state_dir\":{}}}}}",
                json_path_literal(&project_state)
            ),
        )
        .unwrap();

        assert_eq!(
            senpi_omo_children_root(temp.path(), Some(&user_state)),
            project_state.join("children"),
            "the project's own .omo config wins over the user layer"
        );
        assert_eq!(
            senpi_omo_children_root(&temp.path().join("other"), Some(&user_state)),
            user_state.join("children"),
            "a project without its own config inherits the user layer"
        );
    }

    #[test]
    #[serial]
    fn test_senpi_discovers_omo_children_under_a_configured_state_dir() {
        let home_dir = TempDir::new().unwrap();
        let project_dir = TempDir::new().unwrap();
        let state_dir = TempDir::new().unwrap();
        let elsewhere = TempDir::new().unwrap();
        // The project redirects its OmO task state out of `.omo/senpi-task`.
        let omo_dir = project_dir.path().join(".omo");
        fs::create_dir_all(&omo_dir).unwrap();
        fs::write(
            omo_dir.join("omo.jsonc"),
            format!(
                "{{\n  // redirected\n  \"task\": {{ \"state_dir\": {} }},\n}}\n",
                json_path_literal(state_dir.path())
            ),
        )
        .unwrap();
        let child_session = state_dir
            .path()
            .join("children/task-9/sessions/task-9")
            .join("child.jsonl");
        fs::create_dir_all(child_session.parent().unwrap()).unwrap();
        File::create(&child_session).unwrap();
        let global_session = write_senpi_global_session(
            home_dir.path(),
            "--project--",
            "2026-08-31T00-00-00-000Z_global.jsonl",
            project_dir.path(),
        );
        let _env = senpi_test_env_guard();
        let _current_dir = CurrentDirGuard::set(elsewhere.path());

        let result =
            scan_without_extra_dirs(home_dir.path().to_str().unwrap(), &["senpi".to_string()]);

        let canonical_files: HashSet<PathBuf> = result
            .get(ClientId::Senpi)
            .iter()
            .map(|path| path.canonicalize().unwrap())
            .collect();
        assert!(
            canonical_files.contains(&child_session.canonicalize().unwrap()),
            "children under a configured task.state_dir must be discovered"
        );
        assert!(canonical_files.contains(&global_session.canonicalize().unwrap()));
    }

    #[test]
    fn test_discover_senpi_omo_children_roots_dedups_and_skips_missing() {
        let temp = TempDir::new().unwrap();
        let project = temp.path().join("project");
        let children = project.join(".omo").join("senpi-task").join("children");
        fs::create_dir_all(&children).unwrap();
        let sessions_root = temp.path().join("sessions");
        for key in ["--project--", "--project-again--", "--gone--"] {
            let dir = sessions_root.join(key);
            fs::create_dir_all(&dir).unwrap();
            let cwd = if key == "--gone--" {
                temp.path().join("does-not-exist")
            } else {
                project.clone()
            };
            fs::write(
                dir.join("2026-08-31T00-00-00-000Z_s.jsonl"),
                format!(
                    "{{\"type\":\"session\",\"cwd\":{}}}\n",
                    json_path_literal(&cwd)
                ),
            )
            .unwrap();
        }
        // A relative header cwd must never resolve against the process cwd.
        let relative_dir = sessions_root.join("--relative--");
        fs::create_dir_all(&relative_dir).unwrap();
        fs::write(
            relative_dir.join("2026-08-31T00-00-00-000Z_s.jsonl"),
            "{\"type\":\"session\",\"cwd\":\"relative/project\"}\n",
        )
        .unwrap();

        assert_eq!(
            discover_senpi_omo_children_roots(&sessions_root, None),
            vec![children],
            "same project referenced twice must yield one root; missing and relative projects none"
        );
        assert!(
            discover_senpi_omo_children_roots(&temp.path().join("no-such-root"), None).is_empty(),
            "a missing sessions root must discover nothing"
        );
    }

    #[test]
    fn canonical_path_cache_matches_fs_canonicalize_across_regular_unicode_and_depth0_entries() {
        let temp = TempDir::new().unwrap();
        let nested = temp.path().join("sessions/2026/12");
        fs::create_dir_all(&nested).unwrap();
        let regular = nested.join("rollout-café-01.jsonl");
        let second = nested.join("rollout-02.jsonl");
        fs::write(&regular, "{}\n").unwrap();
        fs::write(&second, "{}\n").unwrap();

        let entries = scan_directory_entries(temp.path().to_str().unwrap(), "*.jsonl");
        assert_eq!(entries.len(), 2);
        assert!(entries.iter().all(|e| e.regular_dirent));

        let mut cache = CanonicalPathCache::default();
        for entry in &entries {
            let expected = fs::canonicalize(&entry.path).unwrap();
            assert_eq!(cache.canonicalize_discovered(entry), expected);
            assert_eq!(cache.canonicalize_known(&entry.path), expected);
        }
        assert_eq!(cache.dirs.len(), 1);

        // Single-file root (`depth == 0`) falls back to direct canonicalize.
        let single = scan_directory_entries(regular.to_str().unwrap(), "*.jsonl");
        assert_eq!(single.len(), 1);
        assert!(!single[0].regular_dirent);
        assert_eq!(
            cache.canonicalize_discovered(&single[0]),
            fs::canonicalize(&regular).unwrap()
        );

        let missing = DiscoveredFile {
            path: temp.path().join("missing-dir/ghost.jsonl"),
            regular_dirent: true,
        };
        assert_eq!(cache.canonicalize_discovered(&missing), missing.path);
    }

    #[cfg(unix)]
    #[test]
    fn canonical_path_cache_preserves_symlink_dedup_and_openclaw_ownership() {
        use std::os::unix::fs::symlink;

        let temp = TempDir::new().unwrap();
        let home = temp.path();
        let codex_day = home.join(".codex/sessions/2026/12");
        let oc_dir = home.join(".openclaw/agents/main/agent/codex-home/sessions/2026/12");
        fs::create_dir_all(&codex_day).unwrap();
        fs::create_dir_all(&oc_dir).unwrap();

        let real = codex_day.join("rollout-real.jsonl");
        let oc_file = oc_dir.join("rollout-oc.jsonl");
        fs::write(&real, "{}\n").unwrap();
        fs::write(&oc_file, "{}\n").unwrap();

        symlink(&real, codex_day.join("rollout-link.jsonl")).unwrap();
        // Direct file symlink inside Codex's tree exercises `direct_paths` in `canonicalize_known`.
        symlink(&oc_file, codex_day.join("rollout-oc-link.jsonl")).unwrap();
        // Subtree symlink survives scan-root dedup and exercises `CanonicalPathCache`.
        let dir_link = home.join("linked-codex-subtree");
        let oc_link = home.join("linked-oc-codex");
        symlink(home.join(".codex/sessions/2026"), &dir_link).unwrap();
        symlink(&oc_dir, &oc_link).unwrap();

        let mut settings = ScannerSettings::default();
        settings
            .extra_scan_paths
            .entry("codex".to_string())
            .or_default()
            .extend([dir_link, oc_link]);

        let clients = ["codex".to_string(), "openclaw".to_string()];
        let first = scan_all_clients_with_scanner_settings(
            home.to_str().unwrap(),
            &clients,
            false,
            &settings,
        );
        let second = scan_all_clients_with_scanner_settings(
            home.to_str().unwrap(),
            &clients,
            false,
            &settings,
        );

        assert_eq!(first.get(ClientId::OpenClaw).len(), 1);
        assert_eq!(first.get(ClientId::Codex).len(), 1);
        assert_eq!(first.get(ClientId::Codex), second.get(ClientId::Codex));
        assert_eq!(
            fs::canonicalize(&first.get(ClientId::Codex)[0]).unwrap(),
            fs::canonicalize(&real).unwrap()
        );
    }

    #[test]
    fn test_discover_all_opencode_dbs_unions_xdg_and_orca_accounts_and_dedups_symlinks() {
        let dir = TempDir::new().unwrap();
        let home = dir.path();

        let xdg_opencode = home.join(".local/share/opencode");
        fs::create_dir_all(&xdg_opencode).unwrap();
        let xdg_db = xdg_opencode.join("opencode.db");
        fs::write(&xdg_db, b"").unwrap();
        fs::write(xdg_opencode.join("opencode.db-wal"), b"").unwrap();

        let acct1_dir = home.join(
            "Library/Application Support/orca/managed-data-accounts/opencode/acct-1/data/opencode",
        );
        fs::create_dir_all(&acct1_dir).unwrap();
        let orca_db = acct1_dir.join("opencode.db");
        let orca_channel_db = acct1_dir.join("opencode-nightly.db");
        fs::write(&orca_db, b"").unwrap();
        fs::write(&orca_channel_db, b"").unwrap();
        fs::write(acct1_dir.join("opencode.db-shm"), b"").unwrap();

        // Symlinked Orca mirror under `.config/orca` aliases acct-1 and must collapse.
        let config_accounts = home.join(".config/orca/managed-data-accounts/opencode");
        fs::create_dir_all(&config_accounts).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(
            home.join("Library/Application Support/orca/managed-data-accounts/opencode/acct-1"),
            config_accounts.join("acct-symlink"),
        )
        .unwrap();

        let outside_dir = TempDir::new().unwrap();
        let extra_db = outside_dir.path().join("opencode-stable.db");
        fs::write(&extra_db, b"").unwrap();

        let dbs = discover_all_opencode_dbs(
            home.to_str().unwrap(),
            false,
            &[extra_db.clone(), orca_db.clone()],
        );
        let canonical_set: HashSet<PathBuf> =
            dbs.iter().map(|p| fs::canonicalize(p).unwrap()).collect();

        assert_eq!(dbs.len(), 4);
        assert!(canonical_set.contains(&fs::canonicalize(&xdg_db).unwrap()));
        assert!(canonical_set.contains(&fs::canonicalize(&orca_db).unwrap()));
        assert!(canonical_set.contains(&fs::canonicalize(&orca_channel_db).unwrap()));
        assert!(canonical_set.contains(&fs::canonicalize(&extra_db).unwrap()));
    }

    #[test]
    #[serial]
    fn test_scan_all_clients_claude_drops_orca_opencode_claimed_transcripts() {
        let mut env = EnvGuard::capture(&[
            "TOKSCALE_CONFIG_DIR",
            "XDG_DATA_HOME",
            "XDG_CONFIG_HOME",
            "CLAUDE_CONFIG_DIR",
        ]);
        let config_dir = TempDir::new().unwrap();
        env.set("TOKSCALE_CONFIG_DIR", config_dir.path());
        env.remove("XDG_DATA_HOME");
        env.remove("XDG_CONFIG_HOME");
        env.remove("CLAUDE_CONFIG_DIR");

        let dir = TempDir::new().unwrap();
        let home = dir.path();

        let claude_project = home.join(".claude/projects/proj-a");
        fs::create_dir_all(&claude_project).unwrap();
        let claimed = claude_project.join("claimed-sess.jsonl");
        let unclaimed = claude_project.join("unclaimed-sess.jsonl");
        fs::write(&claimed, b"{}\n").unwrap();
        fs::write(&unclaimed, b"{}\n").unwrap();

        let orca_db_dir = home.join(
            "Library/Application Support/orca/managed-data-accounts/opencode/acct-1/data/opencode",
        );
        fs::create_dir_all(&orca_db_dir).unwrap();
        let orca_db = orca_db_dir.join("opencode.db");
        let conn = rusqlite::Connection::open(&orca_db).unwrap();
        conn.execute_batch(
            "CREATE TABLE session_message (id TEXT PRIMARY KEY, session_id TEXT, type TEXT, data TEXT);",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO session_message VALUES (?1, ?2, ?3, ?4)",
            rusqlite::params![
                "msg-claim",
                "ses-1",
                "assistant",
                r#"{"model":{"id":"opus","providerID":"claude-agent"},"content":[{"type":"text","text":"ok","native":{"sessionID":"claimed-sess","messageID":"m1"}}],"tokens":{"input":10,"output":5,"cache":{"read":0,"write":0}},"time":{"created":1700000000000}}"#,
            ],
        )
        .unwrap();
        drop(conn);

        let result = scan_all_clients_with_scanner_settings(
            home.to_str().unwrap(),
            &["claude".to_string()],
            false,
            &ScannerSettings::default(),
        );
        assert_eq!(result.get(ClientId::Claude), &[unclaimed]);
    }

    #[test]
    fn test_scan_all_clients_antigravity_discovers_orca_acp_and_ide_databases() {
        let dir = TempDir::new().unwrap();
        let home = dir.path();

        let expected_cli_dbs = [
            home.join(".gemini/antigravity-cli/conversations/cli.db"),
            home.join(".gemini/antigravity-acp/conversations/acp.db"),
            home.join("Library/Application Support/orca/agy-sessions/sess-1/conversations/agy.db"),
            home.join(
                "Library/Application Support/orca/antigravity-chat/slot-1/conversations/chat.db",
            ),
        ];
        for path in &expected_cli_dbs {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            File::create(path).unwrap();
        }

        let expected_ext_dbs = [
            home.join(".gemini/antigravity/conversations/ext.db"),
            home.join(".gemini/antigravity-ide/conversations/ide.db"),
            home.join(".gemini/antigravity-insiders/conversations/ins.db"),
        ];
        for path in &expected_ext_dbs {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            File::create(path).unwrap();
        }

        let result = scan_all_clients_with_scanner_settings(
            home.to_str().unwrap(),
            &[
                "antigravity-cli".to_string(),
                "antigravity-extension".to_string(),
            ],
            false,
            &ScannerSettings::default(),
        );

        let cli_db_set: HashSet<PathBuf> = result
            .get(ClientId::AntigravityCli)
            .iter()
            .cloned()
            .collect();
        for expected in &expected_cli_dbs {
            assert!(
                cli_db_set.contains(expected),
                "missing CLI db: {expected:?}"
            );
        }
        assert_eq!(cli_db_set.len(), expected_cli_dbs.len());

        let ext_db_set: HashSet<PathBuf> = result
            .get(ClientId::AntigravityExtension)
            .iter()
            .cloned()
            .collect();
        for expected in &expected_ext_dbs {
            assert!(
                ext_db_set.contains(expected),
                "missing Ext db: {expected:?}"
            );
        }
        assert_eq!(ext_db_set.len(), expected_ext_dbs.len());
    }

    #[test]
    #[serial]
    fn test_scan_all_clients_copilot_honors_copilot_home_when_env_roots_enabled() {
        let mut env = EnvGuard::capture(&["COPILOT_HOME", "COPILOT_OTEL_FILE_EXPORTER_PATH"]);
        env.remove("COPILOT_OTEL_FILE_EXPORTER_PATH");

        let dir = TempDir::new().unwrap();
        let home = dir.path();

        let default_copilot = home.join(".copilot");
        let default_store = default_copilot.join("session-store.db");
        let default_otel = default_copilot.join("otel/default.jsonl");
        fs::create_dir_all(default_otel.parent().unwrap()).unwrap();
        File::create(&default_store).unwrap();
        File::create(&default_otel).unwrap();

        let custom_copilot = TempDir::new().unwrap();
        let custom_store = custom_copilot.path().join("session-store.db");
        let custom_desktop = custom_copilot.path().join("data.db");
        let custom_state = custom_copilot
            .path()
            .join("session-state/sess-1/events.jsonl");
        let custom_otel = custom_copilot.path().join("otel/trace.jsonl");
        fs::create_dir_all(custom_state.parent().unwrap()).unwrap();
        fs::create_dir_all(custom_otel.parent().unwrap()).unwrap();
        File::create(&custom_store).unwrap();
        File::create(&custom_desktop).unwrap();
        File::create(&custom_state).unwrap();
        File::create(&custom_otel).unwrap();

        env.set("COPILOT_HOME", custom_copilot.path());

        let with_env = scan_all_clients_with_scanner_settings(
            home.to_str().unwrap(),
            &["copilot".to_string()],
            true,
            &ScannerSettings::default(),
        );
        assert_eq!(
            with_env.copilot_session_store_db.as_ref(),
            Some(&custom_store)
        );
        assert_eq!(with_env.copilot_desktop_db.as_ref(), Some(&custom_desktop));
        assert_eq!(with_env.copilot_session_state_files, vec![custom_state]);
        assert_eq!(with_env.get(ClientId::Copilot), &[custom_otel]);

        let without_env = scan_all_clients_with_scanner_settings(
            home.to_str().unwrap(),
            &["copilot".to_string()],
            false,
            &ScannerSettings::default(),
        );
        assert_eq!(
            without_env.copilot_session_store_db.as_ref(),
            Some(&default_store)
        );
        assert!(without_env.copilot_desktop_db.is_none());
        assert!(without_env.copilot_session_state_files.is_empty());
        assert_eq!(without_env.get(ClientId::Copilot), &[default_otel]);
    }

    #[test]
    fn test_scan_all_clients_antigravity_discovers_transcripts_including_dbless_orca() {
        let dir = TempDir::new().unwrap();
        let home = dir.path();

        let cli_tr_1 = home.join(
            "Library/Application Support/orca/agy-sessions/sess-dbless/brain/conv-dbless/.system_generated/logs/transcript.jsonl",
        );
        let cli_tr_2 = home
            .join(".gemini/antigravity-cli/brain/conv-cli/.system_generated/logs/transcript.jsonl");
        let ext_tr_1 = home
            .join(".gemini/antigravity-ide/brain/conv-ide/.system_generated/logs/transcript.jsonl");
        for path in [&cli_tr_1, &cli_tr_2, &ext_tr_1] {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, "{}\n").unwrap();
        }

        let result = scan_all_clients_with_scanner_settings(
            home.to_str().unwrap(),
            &[
                "antigravity-cli".to_string(),
                "antigravity-extension".to_string(),
            ],
            false,
            &ScannerSettings::default(),
        );

        let cli_tr_set: HashSet<PathBuf> =
            result.antigravity_cli_transcripts.iter().cloned().collect();
        assert_eq!(cli_tr_set, HashSet::from([cli_tr_1, cli_tr_2]));
        assert_eq!(result.antigravity_extension_transcripts, vec![ext_tr_1]);
    }
}

use crate::clients::ClientId;
use crate::sessions::codex::CodexParseState;
use crate::UnifiedMessage;
use bincode::Options;
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::hash::{Hash, Hasher};
#[cfg(test)]
use std::io::BufReader;
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(test)]
use std::sync::Arc;
use std::sync::{Mutex, OnceLock};
use std::time::UNIX_EPOCH;

// CACHE_FORMAT_VERSION changes only when the serialized storage layout or a
// cross-client type such as UnifiedMessage changes incompatibly. Parser-only
// changes belong in parser_version() so one client cannot evict every other
// client's cached transcripts.
// 2: Related-file fingerprints now retain their paths and whether they were
// absent when cached. Claude sidechain parent candidates can therefore be
// revalidated without reparsing the sidechain on every warm scan, while a
// later-created parent transcript still invalidates the entry.
// 3: UnifiedMessage gained session_title, changing the bincode payload layout.
// 4: UnifiedMessage gained model_attribution_conflicted, changing the bincode
// payload layout.
// 5: Prime Agent entries cache reconciliation accounting beside their messages.
// Version-4 shards have an explicit wire migration below, so other clients stay
// warm and Prime entries need only one rebuild/backfill.
// 6: OpenCode SQLite entries cache the mark an incremental rescan resumes from.
// Both older layouts have wire migrations below, so nothing is discarded --
// which matters most for Claude, whose entries are the only copy of compacted
// history.
// 7: OpenCode incremental marks record row provenance. Version-6 shards have a
// wire migration below: unrelated clients retain their cache, while OpenCode
// keeps its parsed messages and takes one full scan to acquire the new map.
// 8: UnifiedMessage gained service_tier, changing the bincode payload layout.
// Versions 4-7 have wire migrations below so cached messages, including
// Claude's compacted history, survive the layout change. MiMo v8 has its own
// envelope and migrates with its row provenance intact.
// 9: TokenBreakdown gained cache_write_1h, changing the bincode payload
// layout. Version-8 shards have a wire migration below so cached messages,
// including Claude's compacted history, survive the layout change. MiMo v9
// has its own envelope and migrates with its row provenance intact.
// 10: UnifiedMessage gained parent_session_id, changing the bincode payload
// layout. bincode is positional, so versions 4 through 9 carry their own
// message type and migrate with the field empty. Only the Pi-format driver
// populates it, and every client that driver serves reads Stale through the
// parser version, so those entries re-parse rather than migrate.
// 11: Billing identity, raw pricing model and estimate state are retained on
// messages. Entries record a one-time identity backfill generation; released
// v10/v11 MiCode wire migrations preserve all messages and row provenance.
const CACHE_FORMAT_VERSION: u32 = 11;
// MiMo stores exact per-row provenance beside each cached entry. Its envelope
// version moves too because those entries also serialize UnifiedMessage, so
// it stays one ahead of CACHE_FORMAT_VERSION as both move together.
const MICODE_CACHE_FORMAT_VERSION: u32 = 12;
const LEGACY_CACHE_FORMAT_VERSION_V10: u32 = 10;
const LEGACY_MICODE_CACHE_FORMAT_VERSION_V11: u32 = 11;
// Claude checkpoints are a namespace-specific sidecar. Billing changes the
// entry layout and persisted parser state, so retain a decoder for main's v12.
// v14 adds each message's transcript entry uuid beside the entry. A v13 shard
// still loads as current (not migrated): its rows may be the only record of
// turns Claude Code rewrote out of their transcripts, so they must never be
// rebuilt for this; they load with `ClaudeEntryUuid::Unknown`.
const CLAUDE_CACHE_FORMAT_VERSION: u32 = 14;
const LEGACY_CLAUDE_CACHE_FORMAT_VERSION_V13: u32 = 13;
const LEGACY_CLAUDE_CACHE_FORMAT_VERSION_V12: u32 = 12;
// Billing fields change CachedSourceEntry's positional layout. Copilot's
// released v12 envelope must reparse rather than decode it as the new layout.
// Copilot is dispatched by namespace before the other envelope versions.
const COPILOT_CACHE_FORMAT_VERSION: u32 = 21;
const HINDSIGHT_CACHE_FORMAT_VERSION: u32 = 17;
// Store confirmed response IDs outside the shared message layout. This
// preserves unrelated clients' shards, especially retained Claude history.
const CODEX_CACHE_FORMAT_VERSION: u32 = 18;
const GROK_CACHE_FORMAT_VERSION: u32 = 19;
const _: () = assert!(CODEX_CACHE_FORMAT_VERSION > CACHE_FORMAT_VERSION);
// Store the append checkpoint only on Droid shards.
const DROID_CACHE_FORMAT_VERSION: u32 = 20;
const _: () = assert!(DROID_CACHE_FORMAT_VERSION > CACHE_FORMAT_VERSION);
const _: () = assert!(DROID_CACHE_FORMAT_VERSION != CODEX_CACHE_FORMAT_VERSION);
// Gemini appends the headless request scope beside each entry's messages.
const GEMINI_CACHE_FORMAT_VERSION: u32 = 15;
const _: () = assert!(GEMINI_CACHE_FORMAT_VERSION > CACHE_FORMAT_VERSION);
const _: () = assert!(COPILOT_CACHE_FORMAT_VERSION > CACHE_FORMAT_VERSION);
const _: () = assert!(MICODE_CACHE_FORMAT_VERSION > CACHE_FORMAT_VERSION);
const _: () = assert!(CLAUDE_CACHE_FORMAT_VERSION > CACHE_FORMAT_VERSION);
const _: () = assert!(MICODE_CACHE_FORMAT_VERSION != CLAUDE_CACHE_FORMAT_VERSION);
const LEGACY_CACHE_FORMAT_VERSION_V4: u32 = 4;
const LEGACY_CACHE_FORMAT_VERSION_V5: u32 = 5;
const LEGACY_CACHE_FORMAT_VERSION_V6: u32 = 6;
const LEGACY_CACHE_FORMAT_VERSION_V7: u32 = 7;
const LEGACY_CACHE_FORMAT_VERSION_V8: u32 = 8;
const LEGACY_CACHE_FORMAT_VERSION_V9: u32 = 9;
const LEGACY_MICODE_CACHE_FORMAT_VERSION_V10: u32 = 10;
const LEGACY_MICODE_CACHE_FORMAT_VERSION_V9: u32 = 9;
const LEGACY_MICODE_CACHE_FORMAT_VERSION_V8: u32 = 8;
// V2 intentionally starts cold and leaves source-message-cache.bin untouched:
// the monolith did not record a trustworthy parser owner for migration.
const CACHE_SHARD_DIRNAME: &str = "source-message-cache-v2";
const CACHE_LOCK_FILENAME: &str = "source-message-cache.lock";
/// The pre-v2 monolith (`CACHE_FILENAME` in #327, dropped by #856).
///
/// Never read since v2 landed, and nothing rewrites it, so it is dead weight
/// that only grows stale -- a real profile still had 155 MB of it from April.
const LEGACY_MONOLITH_CACHE_FILENAME: &str = "source-message-cache.bin";
const CACHE_SHARD_COUNT: usize = 256;
const MAX_CACHE_SHARD_BYTES: u64 = 256 * 1024 * 1024;
const FINGERPRINT_SAMPLE_BYTES: usize = 4096;
const FINGERPRINT_SAMPLE_POINTS: usize = 5;
const HASH_BUFFER_BYTES: usize = 64 * 1024;

#[cfg(test)]
const SOURCE_CACHE_ABORT_POINT_ENV: &str = "TOKSCALE_TEST_SOURCE_CACHE_ABORT_POINT";
#[cfg(test)]
const SOURCE_CACHE_ABORT_PATHS_ENV: &str = "TOKSCALE_TEST_SOURCE_CACHE_ABORT_PATHS";
#[cfg(test)]
const SOURCE_CACHE_ABORT_MARKER_ENV: &str = "TOKSCALE_TEST_SOURCE_CACHE_ABORT_MARKER";
#[cfg(test)]
static SOURCE_CACHE_COMMITTED_SHARDS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

#[cfg(test)]
fn write_source_cache_abort_marker(point: &str) {
    let marker = std::env::var_os(SOURCE_CACHE_ABORT_MARKER_ENV)
        .expect("source-cache abort child requires a marker path");
    let mut file = File::create(PathBuf::from(marker)).expect("abort marker must be creatable");
    file.write_all(point.as_bytes())
        .expect("abort marker must be writable");
    file.sync_all().expect("abort marker must be durable");
}

#[cfg(test)]
fn abort_source_cache_save_at(point: &str) {
    if std::env::var(SOURCE_CACHE_ABORT_POINT_ENV).as_deref() == Ok(point) {
        write_source_cache_abort_marker(point);
        std::process::abort();
    }
}

#[cfg(test)]
fn abort_source_cache_save_after_first_committed_shard() {
    if std::env::var(SOURCE_CACHE_ABORT_POINT_ENV).as_deref() == Ok("mid-batch")
        && SOURCE_CACHE_COMMITTED_SHARDS.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0
    {
        write_source_cache_abort_marker("mid-batch");
        std::process::abort();
    }
}

#[cfg(test)]
thread_local! {
    static FULL_HASH_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn cache_dir() -> Option<PathBuf> {
    if crate::paths::is_config_dir_overridden()
        || dirs::config_dir().is_some()
        || cfg!(target_os = "macos") && crate::paths::home_dir().is_some()
    {
        Some(crate::paths::get_cache_dir())
    } else {
        fallback_cache_dir()
    }
}

/// Where this process keeps its shards when it does not share them.
static OWN_CACHE_DIR: OnceLock<PathBuf> = OnceLock::new();

fn source_cache_dir() -> Option<PathBuf> {
    OWN_CACHE_DIR.get().cloned().or_else(cache_dir)
}

fn cache_shard_dir() -> Option<PathBuf> {
    Some(source_cache_dir()?.join(CACHE_SHARD_DIRNAME))
}

/// Keep this process's shards in `name` under the cache directory from now on.
///
/// For a process that scans all the time. Another app can bundle a different
/// Tokscale version, and two versions that write different shard formats each
/// discard what the other saved, so both would read the whole history again.
///
/// The first call copies the shards this version can read, because they can
/// hold history that is no longer in any transcript. After an error the shared
/// shards stay in use.
pub fn use_own_source_cache(name: &str) -> std::io::Result<()> {
    let shared = cache_dir().ok_or_else(|| std::io::Error::other("no cache directory"))?;
    let own = shared.join(name);
    copy_readable_shards(&shared, &own)?;
    let _ = OWN_CACHE_DIR.set(own);
    Ok(())
}

fn copy_readable_shards(shared: &Path, own: &Path) -> std::io::Result<()> {
    let open_lock = |dir: &Path| {
        OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(dir.join(CACHE_LOCK_FILENAME))
    };
    ensure_cache_dir(own)?;
    let own_lock = open_lock(own)?;
    fs2::FileExt::lock_exclusive(&own_lock)?;
    let target = own.join(CACHE_SHARD_DIRNAME);
    if target.exists() {
        return Ok(());
    }

    // Renamed once complete, so an interrupted copy is not mistaken for a full one.
    let partial = own.join(format!("{CACHE_SHARD_DIRNAME}.partial"));
    if partial.exists() {
        fs::remove_dir_all(&partial)?;
    }
    ensure_cache_dir(&partial)?;
    let source = shared.join(CACHE_SHARD_DIRNAME);
    if source.exists() {
        let shared_lock = open_lock(shared)?;
        fs2::FileExt::lock_shared(&shared_lock)?;
        for namespace in fs::read_dir(&source)? {
            let namespace = namespace?;
            let name = namespace.file_name();
            let Some(identity) = name.to_str().and_then(CacheIdentity::current_for_namespace)
            else {
                continue;
            };
            let directory = partial.join(&name);
            ensure_cache_dir(&directory)?;
            let shards = fs::read_dir(namespace.path())?
                .map(|shard| shard.map(|shard| shard.file_name()))
                .collect::<std::io::Result<Vec<_>>>()?;
            shards
                .par_iter()
                .filter(|shard| parse_shard_filename(shard).is_some())
                .try_for_each(|shard| {
                    let path = namespace.path().join(shard);
                    match read_shard(&path, identity) {
                        ShardReadStatus::Loaded(_) | ShardReadStatus::Migrated(_) => {
                            fs::copy(&path, directory.join(shard)).map(|_| ())
                        }
                        _ => Ok(()),
                    }
                })?;
        }
    }
    fs::rename(&partial, &target)
}

#[cfg(test)]
pub(crate) fn write_test_source_shard(
    identity: CacheIdentity,
    path: &Path,
    messages: Vec<UnifiedMessage>,
) {
    let entry = CachedSourceEntry::new(
        identity,
        path,
        SourceFingerprint::from_path(path).unwrap(),
        messages,
        Vec::new(),
        None,
    );
    let shard = shard_path(
        &cache_shard_dir().unwrap(),
        &CacheKey::new(identity, path).shard(),
    );
    std::fs::create_dir_all(shard.parent().unwrap()).unwrap();
    write_shard_with_limit(&shard, identity, &[entry], MAX_CACHE_SHARD_BYTES).unwrap();
}

fn cache_lock_path() -> Option<PathBuf> {
    Some(source_cache_dir()?.join(CACHE_LOCK_FILENAME))
}

/// Deletes the pre-v2 monolithic cache file, once per process.
///
/// V2 deliberately never reads it (see the note on `CACHE_SHARD_DIRNAME`), so
/// once the shard directory is in use the monolith is unreachable bytes. It is
/// checked in all three historic homes because #473 moved the cache root and
/// the old copies were left where they were.
///
/// Best-effort on purpose: a read-only cache dir, a permission problem, or a
/// concurrent tokscale winning the race all just leave the file alone. The lock
/// file sharing its stem is still live and is never touched here.
///
/// The `legacy_*` probes return `None` under `TOKSCALE_CONFIG_DIR`, so an
/// isolated profile never reaches into the real cache locations to delete
/// anything.
fn remove_legacy_monolith_cache() {
    let candidates = [
        cache_dir(),
        crate::paths::legacy_dirs_cache_dir(),
        crate::paths::legacy_dot_cache_tokscale_dir(),
    ];
    for dir in candidates.into_iter().flatten() {
        let _ = fs::remove_file(dir.join(LEGACY_MONOLITH_CACHE_FILENAME));
    }
}

/// `Once` wrapper for the hot path. Split from the body above so tests can
/// exercise the removal itself -- a process-wide `Once` fires for whichever
/// test runs first and is invisible to every other one.
fn remove_legacy_monolith_cache_once() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(remove_legacy_monolith_cache);
}

fn fallback_cache_dir() -> Option<PathBuf> {
    std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .map(|path| path.join("tokscale"))
        .or_else(user_scoped_temp_dir)
}

#[cfg(unix)]
fn user_scoped_temp_dir() -> Option<PathBuf> {
    let uid = unsafe { libc::geteuid() };
    Some(std::env::temp_dir().join(format!("tokscale-uid-{uid}")))
}

#[cfg(not(unix))]
fn user_scoped_temp_dir() -> Option<PathBuf> {
    std::env::var_os("USERNAME")
        .or_else(|| std::env::var_os("USER"))
        .map(|user| {
            let mut path = std::env::temp_dir();
            path.push(format!("tokscale-user-{}", user.to_string_lossy()));
            path
        })
}

fn ensure_cache_dir(dir: &Path) -> std::io::Result<()> {
    if let Ok(metadata) = fs::symlink_metadata(dir) {
        if metadata.file_type().is_symlink() || !metadata.file_type().is_dir() {
            return Err(std::io::Error::other(
                "cache directory is not a real directory",
            ));
        }
    }
    fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

static WARNED_CONTEXTS: OnceLock<Mutex<HashSet<&'static str>>> = OnceLock::new();

fn warned_contexts() -> &'static Mutex<HashSet<&'static str>> {
    WARNED_CONTEXTS.get_or_init(|| Mutex::new(HashSet::new()))
}

fn warn_cache_failure_once(context: &'static str, path: &Path, error: &impl std::fmt::Display) {
    warn_cache_failure_once_in(warned_contexts(), context, path, error);
}

/// The once-only set is a parameter purely so the poisoned-set regression test
/// can supply its own. Mutex poisoning is irreversible, so a test that poisoned
/// the process-global set would leave every later test in the binary depending
/// on the very recovery it is checking. Production has exactly one caller and
/// it always passes `warned_contexts()`, so the once-per-process,
/// once-per-context semantics are unchanged.
fn warn_cache_failure_once_in(
    warned: &Mutex<HashSet<&'static str>>,
    context: &'static str,
    path: &Path,
    error: &impl std::fmt::Display,
) {
    tracing::warn!(path = %path.display(), %error, %context, "source message cache failure");

    // Most non-TUI commands (including `submit`) do not install a tracing
    // subscriber. Surface persistence failures directly once per process so a
    // permanently cold cache can never fail silently again. The TUI owns raw
    // mode and the alternate screen for its whole run, so a raw stdio write
    // there corrupts the rendered display. Defer that fallback until the TUI
    // restores the terminal instead of consuming the once-only warning while
    // leaving the user with no visible diagnostic (#941).
    // Recover from a poisoned set the way tui_signal does: an unrelated panic
    // elsewhere must not be what silences the diagnostic this block exists to
    // guarantee. The set only tracks which contexts were already reported, so
    // its contents stay meaningful across an unwind.
    if warned
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .insert(context)
    {
        crate::tui_signal::emit_or_defer_stderr(format!(
            "tokscale: warning: {context} ({}): {error}",
            path.display()
        ));
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub(crate) struct FileSampleHash {
    pub offset: u64,
    pub len: u64,
    pub hash: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct SourceFingerprint {
    pub size: u64,
    pub modified_ns: u64,
    pub sample_hashes: Vec<FileSampleHash>,
    pub content_hash: [u8; 32],
    pub related_files: Vec<RelatedFileFingerprint>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub(crate) struct RelatedFileFingerprint {
    pub suffix: String,
    pub path: CachedPath,
    pub exists: bool,
    pub size: u64,
    pub modified_ns: u64,
    pub sample_hashes: Vec<FileSampleHash>,
    pub content_hash: [u8; 32],
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum FingerprintStatus {
    /// Size and nanosecond mtime still match for the source and every parser
    /// sidecar, and their bounded samples still match. No full-file SHA-256 was
    /// computed, so a warm scan reads at most 20 KiB per watched file.
    Unchanged,
    /// Metadata changed, so a complete fingerprint was rebuilt to distinguish
    /// a real content change from a metadata-only touch.
    Changed(SourceFingerprint),
}

impl SourceFingerprint {
    pub(crate) fn modified_ms(&self) -> i64 {
        (self.modified_ns / 1_000_000) as i64
    }

    pub(crate) fn from_path(path: &Path) -> Option<Self> {
        Self::from_path_with_related(path, std::iter::empty())
    }

    /// Fingerprint a Codex source together with the exact decoded archive limit
    /// that governs compressed rollouts. The virtual related-file marker reuses
    /// the existing cache wire layout, so retained-history cache formats do not
    /// need a lossy global migration for this Codex-only parser input.
    pub(crate) fn from_codex_path(path: &Path) -> Option<Self> {
        let mut fingerprint = Self::from_path(path)?;
        if crate::sessions::utils::is_zst_path(path) {
            fingerprint
                .related_files
                .push(codex_archive_limit_fingerprint(path));
        }
        Some(fingerprint)
    }

    #[cfg(test)]
    pub(crate) fn from_sqlite_path(path: &Path) -> Option<Self> {
        let related_paths = ["-wal"]
            .into_iter()
            .map(|suffix| (suffix.to_string(), append_path_suffix(path, suffix)));
        Self::from_path_with_related_mode(path, related_paths, ContentHashMode::SamplesOnly)
    }

    /// Fingerprint for a Jcode session snapshot and its append-only journal
    /// sidecar. Jcode persists recent changes in `session_*.journal.jsonl`
    /// until the next checkpoint rewrites the snapshot, so the source-message
    /// cache must invalidate when either file changes.
    #[cfg(test)]
    pub(crate) fn from_jcode_path(path: &Path) -> Option<Self> {
        let related_paths = std::iter::once((
            ".journal.jsonl".to_string(),
            crate::sessions::jcode::jcode_journal_path(path),
        ));
        Self::from_path_with_related(path, related_paths)
    }

    /// Fingerprint for a Roo-family task (`ui_messages.json`) and its sibling
    /// `api_conversation_history.json`. `parse_roo_kilo_file` reads the history
    /// sibling for the model and agent, so a history-only rewrite (the UI file
    /// unchanged) must still invalidate the cache or reports keep stale
    /// model/agent/pricing.
    #[cfg(test)]
    pub(crate) fn from_roo_path(path: &Path) -> Option<Self> {
        let history = path
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join("api_conversation_history.json");
        let related_paths = std::iter::once(("api_conversation_history.json".to_string(), history));
        Self::from_path_with_related(path, related_paths)
    }

    /// Fingerprint for a Claude Code JSONL file that may have a sibling `.meta.json`
    /// sidecar. When the sidecar appears or changes (e.g. after a Claude Code upgrade),
    /// the fingerprint changes and the cache invalidates.
    #[cfg(test)]
    pub(crate) fn from_claude_code_path_with_home(
        path: &Path,
        home_dir: Option<&Path>,
    ) -> Option<Self> {
        let mut related = Vec::new();

        if let Some(stem) = crate::sessions::claudecode::transcript_stem(path) {
            let meta_filename = format!("{}.meta.json", stem);
            related.push((".meta.json".to_string(), path.with_file_name(meta_filename)));
        }

        if let Some(variant_path) = crate::cc_mirror::variant_file_for_session_path(path, home_dir)
        {
            related.push(("cc-mirror/variant.json".to_string(), variant_path));
        }
        related.extend(claude_parent_paths_for_fingerprint(
            crate::sessions::claudecode::parent_session_paths_for_cache(path),
        ));

        Self::from_path_with_related(path, related)
    }

    /// Fingerprint for a Grok source and every file or directory read by its
    /// parser for rollup and session metadata. Unified-log parsing also reads
    /// metadata across the complete sessions tree.
    #[cfg(test)]
    pub(crate) fn from_grok_path(path: &Path) -> Option<Self> {
        Self::from_path_with_related(path, crate::sessions::grok::grok_related_paths(path))
    }

    /// Fingerprint for a Kiro source file. IDE sessions consume a sibling
    /// `messages.jsonl`, while CLI `*.json` headers consume same-stem `*.jsonl`.
    /// Global-storage and `.chat` snapshots are self-contained.
    #[cfg(test)]
    pub(crate) fn from_kiro_path(path: &Path) -> Option<Self> {
        let Some(messages) = crate::sessions::kiro::kiro_related_messages_path(path) else {
            return Self::from_path(path);
        };
        let related_paths = std::iter::once(("messages.jsonl".to_string(), messages));
        Self::from_path_with_related(path, related_paths)
    }

    #[cfg(test)]
    pub(crate) fn from_droid_path(path: &Path) -> Option<Self> {
        let Some(jsonl) = crate::sessions::droid::droid_jsonl_path(path) else {
            return Self::from_path(path);
        };
        let related_paths = std::iter::once(("session.jsonl".to_string(), jsonl));
        Self::from_path_with_related(path, related_paths)
    }

    /// Fingerprint for an fx usage snapshot together with the sibling
    /// `session.json` its parse reads for the workspace root and the
    /// authoritative timestamps, so a sidecar-only rewrite (the snapshot
    /// untouched) cannot serve stale workspace attribution or stale day
    /// placement.
    ///
    /// The shared `sessions/index.json` is deliberately absent: one file backs
    /// every fx session, so folding it in would make each newly appended
    /// session invalidate every other session's entry. The title it carries is
    /// resolved after the cache instead — see
    /// `crate::sessions::fx::apply_session_titles`.
    #[cfg(test)]
    pub(crate) fn from_fx_path(path: &Path) -> Option<Self> {
        Self::from_path_with_related_mode(
            path,
            fx_related_paths(path),
            ContentHashMode::SamplesOnly,
        )
    }

    #[cfg(test)]
    pub(crate) fn from_kimi_path(path: &Path) -> Option<Self> {
        if crate::sessions::kimi::is_kimi_code_path(path) {
            return Self::from_path(path);
        }
        let Some(config) = crate::sessions::kimi::kimi_config_path(path) else {
            return Self::from_path(path);
        };
        let related_paths = std::iter::once(("config.json".to_string(), config));
        Self::from_path_with_related(path, related_paths)
    }

    pub(crate) fn check_path(path: &Path, cached: Option<&Self>) -> Option<FingerprintStatus> {
        Self::check_path_with_related(path, std::iter::empty(), cached)
    }

    pub(crate) fn check_codex_path(
        path: &Path,
        cached: Option<&Self>,
    ) -> Option<FingerprintStatus> {
        if !crate::sessions::utils::is_zst_path(path) {
            // A growing rollout needs both the old prefix and the new digest.
            // Defer hashing until we know the checkpoint boundary.
            return Self::check_path_samples_only(path, cached);
        }

        if let Some(cached) = cached {
            let expected = codex_archive_limit_fingerprint(path);
            if cached.related_files.as_slice() == [expected]
                && primary_fingerprint_matches(path, cached)?
            {
                return Some(FingerprintStatus::Unchanged);
            }
        }

        Self::from_codex_path(path).map(FingerprintStatus::Changed)
    }

    /// Check the source without computing a whole-file hash on a miss.
    pub(crate) fn check_path_samples_only(
        path: &Path,
        cached: Option<&Self>,
    ) -> Option<FingerprintStatus> {
        Self::check_path_with_related_mode(
            path,
            std::iter::empty(),
            cached,
            ContentHashMode::SamplesOnly,
        )
    }

    /// Fingerprint a Qoder transcript together with its optional subagent
    /// `.meta.json` sidecar and every discovered `sessionMigration.sqlite`
    /// ledger (plus `-wal`). A migration ledger write can suppress an imported
    /// prefix even when the transcript file itself is untouched.
    pub(crate) fn check_qoder_path_with_meta_and_migration_dbs_samples_only(
        path: &Path,
        migration_db_paths: &[PathBuf],
        cached: Option<&Self>,
    ) -> Option<FingerprintStatus> {
        let meta_related = path.file_stem().and_then(|stem| stem.to_str()).map(|stem| {
            (
                ".meta.json".to_string(),
                path.with_file_name(format!("{stem}.meta.json")),
            )
        });
        let db_related = migration_db_paths
            .iter()
            .enumerate()
            .flat_map(|(index, db_path)| {
                let prefix = format!("qoder-migration-db-{index}");
                [
                    (prefix.clone(), db_path.clone()),
                    (format!("{prefix}-wal"), append_path_suffix(db_path, "-wal")),
                ]
            });
        let related_paths = meta_related.into_iter().chain(db_related);
        Self::check_path_with_related_mode(
            path,
            related_paths,
            cached,
            ContentHashMode::SamplesOnly,
        )
    }

    pub(crate) fn check_sqlite_path(
        path: &Path,
        cached: Option<&Self>,
    ) -> Option<FingerprintStatus> {
        let related_paths = ["-wal"]
            .into_iter()
            .map(|suffix| (suffix.to_string(), append_path_suffix(path, suffix)));
        // SQLite databases can be tens of GB; skip the whole-file content hash
        // (size + mtime + samples detect changes, and no SQLite source reads
        // content_hash). See ContentHashMode.
        Self::check_path_with_related_mode(
            path,
            related_paths,
            cached,
            ContentHashMode::SamplesOnly,
        )
    }

    /// Build an exact full-content fingerprint for a Devin CLI per-session
    /// `sessions/<id>/log.jsonl` alongside its sibling `meta.json` (which
    /// supplies the authoritative session id, fallback model, and workspace
    /// directory). Both files are hashed with SHA-256 so an in-place edit that
    /// preserves size, mtime, and sampled bytes cannot go undetected.
    pub(crate) fn from_devin_cli_log_path(path: &Path) -> Option<Self> {
        let related_paths = std::iter::once((
            "meta.json".to_string(),
            crate::sessions::devin::devin_cli_session_meta_path(path),
        ));
        Self::from_path_with_related_mode(path, related_paths, ContentHashMode::Full)
    }

    /// Validate a Devin CLI `sessions/<id>/log.jsonl` and sibling `meta.json`
    /// against an exact full-content snapshot. Unlike sample-only checks, every
    /// warm hit and post-read verification compares full SHA-256 content hashes
    /// for both files.
    pub(crate) fn check_devin_cli_log_path(
        path: &Path,
        cached: Option<&Self>,
    ) -> Option<FingerprintStatus> {
        let current = Self::from_devin_cli_log_path(path)?;
        if cached.is_some_and(|expected| *expected == current) {
            Some(FingerprintStatus::Unchanged)
        } else {
            Some(FingerprintStatus::Changed(current))
        }
    }

    /// Verify that a parsed Devin CLI session log/meta byte snapshot matches
    /// the exact full-content fingerprint captured for this entry.
    pub(crate) fn matches_devin_cli_log_snapshot(
        &self,
        snapshot: &crate::sessions::devin::DevinCliLogSnapshot,
    ) -> bool {
        if self.size != snapshot.log.size || self.content_hash != snapshot.log.hash {
            return false;
        }
        let Some(meta_fp) = self
            .related_files
            .iter()
            .find(|related| related.suffix == "meta.json")
        else {
            return false;
        };
        match snapshot.meta {
            Some(meta) => {
                meta_fp.exists && meta_fp.size == meta.size && meta_fp.content_hash == meta.hash
            }
            None => !meta_fp.exists,
        }
    }

    /// Fold every discovered Devin CLI `sessions/*/meta.json` into a single
    /// virtual related-file fingerprint so Desktop ACP files can watch all CLI
    /// session metadata without O(N_desktop * N_metas) per-file probing.
    ///
    /// Returns `Some(None)` when `meta_paths` is empty so legacy SQLite-only
    /// Desktop cache entries keep an identical related-file shape, `Some(Some(_))`
    /// when every metadata file was probed cleanly (including `NotFound`), and
    /// `None` if probing a metadata file failed with a non-`NotFound` I/O error.
    pub(crate) fn devin_cli_metas_fingerprint(
        meta_paths: &[PathBuf],
    ) -> Option<Option<RelatedFileFingerprint>> {
        if meta_paths.is_empty() {
            return Some(None);
        }

        let mut sorted_paths: Vec<&PathBuf> = meta_paths.iter().collect();
        sorted_paths.sort();
        sorted_paths.dedup();

        let mut hasher = Sha256::new();
        hasher.update(b"devin-cli-metas-v2\0");
        hasher.update((sorted_paths.len() as u64).to_le_bytes());
        for meta_path in &sorted_paths {
            let mut path_hasher = Sha256::new();
            CachedPath::from_path(meta_path).update_digest(&mut path_hasher);
            hasher.update(path_hasher.finalize());
            match meta_path.metadata() {
                Ok(metadata) => {
                    let size = metadata.len();
                    let modified_ns = metadata
                        .modified()
                        .ok()?
                        .duration_since(UNIX_EPOCH)
                        .ok()?
                        .as_nanos() as u64;
                    let content_hash = if metadata.is_dir() {
                        [0_u8; 32]
                    } else {
                        hash_prefix(meta_path, size)?
                    };
                    hasher.update([1u8]);
                    hasher.update(size.to_le_bytes());
                    hasher.update(modified_ns.to_le_bytes());
                    hasher.update(content_hash);
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    hasher.update([0u8]);
                }
                Err(_) => return None,
            }
        }

        Some(Some(RelatedFileFingerprint {
            suffix: DEVIN_CLI_METAS_FINGERPRINT_SUFFIX.to_string(),
            path: CachedPath::from_path(Path::new("")),
            exists: true,
            size: sorted_paths.len() as u64,
            modified_ns: 0,
            sample_hashes: Vec::new(),
            content_hash: hasher.finalize().into(),
        }))
    }

    /// Fingerprint a Devin Desktop ACP source (`acp-events/*.ndjson` or
    /// `acp-messages/*.db`) together with its own `-wal` (for SQLite stores),
    /// every CLI SQLite database, and an optional precomputed digest of CLI
    /// `sessions/*/meta.json` files.
    pub(crate) fn check_devin_desktop_path_with_meta_digest(
        path: &Path,
        devin_db_paths: &[PathBuf],
        meta_digest: Option<&RelatedFileFingerprint>,
        cached: Option<&Self>,
    ) -> Option<FingerprintStatus> {
        let mut related_paths: Vec<(String, PathBuf)> =
            Vec::with_capacity(devin_db_paths.len() * 2 + 1);
        if crate::sessions::devin::is_devin_desktop_sqlite_path(path) {
            related_paths.push(("-wal".to_string(), append_path_suffix(path, "-wal")));
        }
        for (index, db_path) in devin_db_paths.iter().enumerate() {
            let prefix = format!("devin-cli-db-{index}");
            related_paths.push((prefix.clone(), db_path.clone()));
            related_paths.push((format!("{prefix}-wal"), append_path_suffix(db_path, "-wal")));
        }

        let cache_hit = cached.is_some_and(|fingerprint| {
            primary_fingerprint_matches(path, fingerprint).unwrap_or(false)
                && related_fingerprint_metadata_matches_with_virtual(
                    &related_paths,
                    meta_digest,
                    fingerprint,
                )
                .unwrap_or(false)
        });
        if cache_hit {
            return Some(FingerprintStatus::Unchanged);
        }

        let mut fingerprint =
            Self::from_path_with_related_mode(path, related_paths, ContentHashMode::SamplesOnly)?;
        if let Some(meta_fp) = meta_digest {
            fingerprint.related_files.push(meta_fp.clone());
            fingerprint
                .related_files
                .sort_by(|left, right| left.suffix.cmp(&right.suffix));
        }
        Some(FingerprintStatus::Changed(fingerprint))
    }

    /// Fingerprint a Devin Desktop ACP source together with every CLI database
    /// or `sessions/*/meta.json` that can resolve its session metadata. A lookup
    /// source change can alter a cached Desktop message even when the Desktop
    /// store is untouched, so lookup inputs must be watched as related files.
    #[cfg(test)]
    pub(crate) fn check_devin_desktop_path_samples_only(
        path: &Path,
        devin_lookup_paths: &[PathBuf],
        cached: Option<&Self>,
    ) -> Option<FingerprintStatus> {
        let mut devin_db_paths = Vec::new();
        let mut devin_meta_paths = Vec::new();
        for lookup_path in devin_lookup_paths {
            if crate::sessions::devin::is_devin_cli_meta_path(lookup_path) {
                devin_meta_paths.push(lookup_path.clone());
            } else if crate::sessions::devin::is_devin_cli_session_log_path(lookup_path) {
                devin_meta_paths.push(crate::sessions::devin::devin_cli_session_meta_path(
                    lookup_path,
                ));
            } else {
                devin_db_paths.push(lookup_path.clone());
            }
        }
        let meta_digest = Self::devin_cli_metas_fingerprint(&devin_meta_paths)?;
        Self::check_devin_desktop_path_with_meta_digest(
            path,
            &devin_db_paths,
            meta_digest.as_ref(),
            cached,
        )
    }

    pub(crate) fn check_jcode_path_samples_only(
        path: &Path,
        cached: Option<&Self>,
    ) -> Option<FingerprintStatus> {
        Self::check_jcode_path_with_mode(path, cached, ContentHashMode::SamplesOnly)
    }

    fn check_jcode_path_with_mode(
        path: &Path,
        cached: Option<&Self>,
        mode: ContentHashMode,
    ) -> Option<FingerprintStatus> {
        let related_paths = std::iter::once((
            ".journal.jsonl".to_string(),
            crate::sessions::jcode::jcode_journal_path(path),
        ));
        Self::check_path_with_related_mode(path, related_paths, cached, mode)
    }

    pub(crate) fn check_roo_path_samples_only(
        path: &Path,
        cached: Option<&Self>,
    ) -> Option<FingerprintStatus> {
        Self::check_roo_path_with_mode(path, cached, ContentHashMode::SamplesOnly)
    }

    pub(crate) fn check_cline_path_samples_only(
        path: &Path,
        cached: Option<&Self>,
    ) -> Option<FingerprintStatus> {
        let related_paths = if crate::sessions::cline::is_cline_cli_messages_path(path) {
            std::iter::once((
                "manifest.json".to_string(),
                crate::sessions::cline::cline_cli_manifest_path(path),
            ))
            .collect::<Vec<_>>()
        } else {
            let history = path
                .parent()
                .unwrap_or_else(|| Path::new("."))
                .join("api_conversation_history.json");
            vec![("api_conversation_history.json".to_string(), history)]
        };
        Self::check_path_with_related_mode(
            path,
            related_paths,
            cached,
            ContentHashMode::SamplesOnly,
        )
    }

    fn check_roo_path_with_mode(
        path: &Path,
        cached: Option<&Self>,
        mode: ContentHashMode,
    ) -> Option<FingerprintStatus> {
        let history = path
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join("api_conversation_history.json");
        let related_paths = std::iter::once(("api_conversation_history.json".to_string(), history));
        Self::check_path_with_related_mode(path, related_paths, cached, mode)
    }

    pub(crate) fn check_claude_code_path_with_home_samples_only(
        path: &Path,
        cached: Option<&Self>,
        home_dir: Option<&Path>,
    ) -> Option<FingerprintStatus> {
        Self::check_claude_code_path_with_home_mode(
            path,
            cached,
            home_dir,
            ContentHashMode::SamplesOnly,
        )
    }

    fn check_claude_code_path_with_home_mode(
        path: &Path,
        cached: Option<&Self>,
        home_dir: Option<&Path>,
        mode: ContentHashMode,
    ) -> Option<FingerprintStatus> {
        let mut related = Vec::new();

        if let Some(stem) = crate::sessions::claudecode::transcript_stem(path) {
            let meta_filename = format!("{}.meta.json", stem);
            related.push((".meta.json".to_string(), path.with_file_name(meta_filename)));
        }

        if let Some(variant_path) = crate::cc_mirror::variant_file_for_session_path(path, home_dir)
        {
            related.push(("cc-mirror/variant.json".to_string(), variant_path));
        }

        let primary_matches =
            cached.and_then(|fingerprint| primary_fingerprint_matches(path, fingerprint));
        let parent_paths = cached
            .filter(|_| primary_matches == Some(true))
            .map(cached_claude_parent_paths)
            .unwrap_or_else(|| {
                claude_parent_paths_for_fingerprint(
                    crate::sessions::claudecode::parent_session_paths_for_cache(path),
                )
            });
        related.extend(parent_paths);

        Self::check_path_with_related_mode_and_primary(path, related, cached, mode, primary_matches)
    }

    pub(crate) fn check_grok_path_samples_only(
        path: &Path,
        cached: Option<&Self>,
    ) -> Option<FingerprintStatus> {
        Self::check_grok_path_with_mode(path, cached, ContentHashMode::SamplesOnly)
    }

    fn check_grok_path_with_mode(
        path: &Path,
        cached: Option<&Self>,
        mode: ContentHashMode,
    ) -> Option<FingerprintStatus> {
        let related_paths = crate::sessions::grok::grok_related_paths(path);
        Self::check_path_with_related_mode(path, related_paths, cached, mode)
    }

    /// Fingerprint for a Vibe `meta.json` together with the recovery journal
    /// segments its parse reads. Unified-layout usage lives in
    /// `journal/*.jsonl`, so an append or a rotation that changes the retained
    /// segment set changes the parse result without touching `meta.json`.
    #[cfg(test)]
    pub(crate) fn from_vibe_path(path: &Path) -> Option<Self> {
        Self::from_path_with_related_mode(
            path,
            crate::sessions::vibe::vibe_journal_paths(path),
            ContentHashMode::SamplesOnly,
        )
    }

    pub(crate) fn check_vibe_path_samples_only(
        path: &Path,
        cached: Option<&Self>,
    ) -> Option<FingerprintStatus> {
        Self::check_path_with_related_mode(
            path,
            crate::sessions::vibe::vibe_journal_paths(path),
            cached,
            ContentHashMode::SamplesOnly,
        )
    }

    pub(crate) fn check_kiro_path_samples_only(
        path: &Path,
        cached: Option<&Self>,
    ) -> Option<FingerprintStatus> {
        Self::check_kiro_path_with_mode(path, cached, ContentHashMode::SamplesOnly)
    }

    fn check_kiro_path_with_mode(
        path: &Path,
        cached: Option<&Self>,
        mode: ContentHashMode,
    ) -> Option<FingerprintStatus> {
        let Some(messages) = crate::sessions::kiro::kiro_related_messages_path(path) else {
            return Self::check_path_with_related_mode(path, std::iter::empty(), cached, mode);
        };
        let related_paths = std::iter::once(("messages.jsonl".to_string(), messages));
        Self::check_path_with_related_mode(path, related_paths, cached, mode)
    }

    fn droid_transcript(&self) -> Option<&RelatedFileFingerprint> {
        self.related_files
            .iter()
            .find(|file| file.suffix == "session.jsonl" && file.exists)
    }

    pub(crate) fn droid_transcript_size(&self) -> Option<u64> {
        self.droid_transcript().map(|file| file.size)
    }

    /// Check the old samples at their original offsets. New tail sample
    /// positions shift on append and cannot be compared directly. Droid logs
    /// normally append; this detects sampled rewrites, not arbitrary edits
    /// between sample positions.
    pub(crate) fn droid_transcript_prefix_matches(&self, current: &Self) -> Option<bool> {
        let Some((previous, current)) = self.droid_transcript().zip(current.droid_transcript())
        else {
            return Some(false);
        };
        if previous == current {
            return Some(true);
        }
        if previous.path != current.path || previous.size > current.size {
            return Some(false);
        }
        let samples = compute_sample_hashes(&current.path.to_path_buf(), previous.size)?;
        Some(samples == previous.sample_hashes)
    }

    pub(crate) fn check_droid_path_samples_only(
        path: &Path,
        cached: Option<&Self>,
    ) -> Option<FingerprintStatus> {
        let status = Self::check_droid_path_with_mode(path, cached, ContentHashMode::SamplesOnly)?;
        if cached.and_then(Self::droid_transcript_size).is_some()
            && matches!(&status, FingerprintStatus::Changed(current) if current.droid_transcript_size().is_none())
        {
            // The settings still exist, but the previously observed sidecar
            // is absent. Preserve the prior allocation until it reappears.
            return None;
        }
        Some(status)
    }

    fn check_droid_path_with_mode(
        path: &Path,
        cached: Option<&Self>,
        mode: ContentHashMode,
    ) -> Option<FingerprintStatus> {
        let Some(jsonl) = crate::sessions::droid::droid_jsonl_path(path) else {
            return Self::check_path_with_related_mode(path, std::iter::empty(), cached, mode);
        };
        let related_paths = std::iter::once(("session.jsonl".to_string(), jsonl));
        Self::check_path_with_related_mode(path, related_paths, cached, mode)
    }

    pub(crate) fn check_kimi_path_samples_only(
        path: &Path,
        cached: Option<&Self>,
    ) -> Option<FingerprintStatus> {
        Self::check_kimi_path_with_mode(path, cached, ContentHashMode::SamplesOnly)
    }

    /// See [`SourceFingerprint::from_fx_path`] for why only the per-session
    /// `session.json` participates and the shared index does not.
    pub(crate) fn check_fx_path_samples_only(
        path: &Path,
        cached: Option<&Self>,
    ) -> Option<FingerprintStatus> {
        Self::check_path_with_related_mode(
            path,
            fx_related_paths(path),
            cached,
            ContentHashMode::SamplesOnly,
        )
    }

    /// Stats are append-only JSONL; use bounded samples to avoid hashing a
    /// growing daily log on every warm scan.
    pub(crate) fn check_reasonix_path_samples_only(
        path: &Path,
        cached: Option<&Self>,
    ) -> Option<FingerprintStatus> {
        Self::check_path_with_related_mode(
            path,
            std::iter::empty(),
            cached,
            ContentHashMode::SamplesOnly,
        )
    }

    fn check_kimi_path_with_mode(
        path: &Path,
        cached: Option<&Self>,
        mode: ContentHashMode,
    ) -> Option<FingerprintStatus> {
        if crate::sessions::kimi::is_kimi_code_path(path) {
            return Self::check_path_with_related_mode(path, std::iter::empty(), cached, mode);
        }
        let Some(config) = crate::sessions::kimi::kimi_config_path(path) else {
            return Self::check_path_with_related_mode(path, std::iter::empty(), cached, mode);
        };
        let related_paths = std::iter::once(("config.json".to_string(), config));
        Self::check_path_with_related_mode(path, related_paths, cached, mode)
    }

    pub(crate) fn check_mcode_path(
        path: &Path,
        cached: Option<&Self>,
    ) -> Option<FingerprintStatus> {
        use crate::sessions::mcode::runtime;
        if !runtime::is_manifest(path) {
            return Self::check_path_samples_only(path, cached);
        }
        let related = runtime::related_files(path)?;
        Self::check_path_with_related_mode(path, related, cached, ContentHashMode::SamplesOnly)
    }

    fn check_path_with_related<I>(
        path: &Path,
        related_paths: I,
        cached: Option<&Self>,
    ) -> Option<FingerprintStatus>
    where
        I: IntoIterator<Item = (String, PathBuf)>,
    {
        Self::check_path_with_related_mode(path, related_paths, cached, ContentHashMode::Full)
    }

    fn check_path_with_related_mode<I>(
        path: &Path,
        related_paths: I,
        cached: Option<&Self>,
        mode: ContentHashMode,
    ) -> Option<FingerprintStatus>
    where
        I: IntoIterator<Item = (String, PathBuf)>,
    {
        Self::check_path_with_related_mode_and_primary(path, related_paths, cached, mode, None)
    }

    fn check_path_with_related_mode_and_primary<I>(
        path: &Path,
        related_paths: I,
        cached: Option<&Self>,
        mode: ContentHashMode,
        primary_matches: Option<bool>,
    ) -> Option<FingerprintStatus>
    where
        I: IntoIterator<Item = (String, PathBuf)>,
    {
        let related_paths: Vec<(String, PathBuf)> = related_paths.into_iter().collect();
        let cache_hit = cached.is_some_and(|fingerprint| {
            primary_matches
                .unwrap_or_else(|| primary_fingerprint_matches(path, fingerprint).unwrap_or(false))
                && related_fingerprint_metadata_matches(&related_paths, fingerprint)
                    .unwrap_or(false)
        });
        if cache_hit {
            return Some(FingerprintStatus::Unchanged);
        }

        Self::from_path_with_related_mode(path, related_paths, mode).map(FingerprintStatus::Changed)
    }

    fn from_path_with_related<I>(path: &Path, related_paths: I) -> Option<Self>
    where
        I: IntoIterator<Item = (String, PathBuf)>,
    {
        Self::from_path_with_related_mode(path, related_paths, ContentHashMode::Full)
    }

    fn from_path_with_related_mode<I>(
        path: &Path,
        related_paths: I,
        mode: ContentHashMode,
    ) -> Option<Self>
    where
        I: IntoIterator<Item = (String, PathBuf)>,
    {
        let (size, modified_ns, sample_hashes, content_hash) = file_fingerprint_parts(path, mode)?;
        let mut related_files: Vec<RelatedFileFingerprint> = related_paths
            .into_iter()
            .map(|(suffix, related_path)| {
                RelatedFileFingerprint::from_path(suffix, &related_path, mode)
            })
            .collect::<Option<_>>()?;
        related_files.sort_by(|left, right| left.suffix.cmp(&right.suffix));

        Some(Self {
            size,
            modified_ns,
            sample_hashes,
            content_hash,
            related_files,
        })
    }
}

const CODEX_ARCHIVE_LIMIT_FINGERPRINT_SUFFIX: &str = "tokscale-config:codex-max-decoded-bytes";
const DEVIN_CLI_METAS_FINGERPRINT_SUFFIX: &str = "devin-cli-metas";

fn codex_archive_limit_fingerprint(path: &Path) -> RelatedFileFingerprint {
    // This is a virtual parser input, not a file probe. `size` is an existing
    // exact u64 wire field, and the fixed suffix distinguishes it from genuine
    // sidecars. Keeping the source path avoids persisting any additional path.
    RelatedFileFingerprint {
        suffix: CODEX_ARCHIVE_LIMIT_FINGERPRINT_SUFFIX.to_string(),
        path: CachedPath::from_path(path),
        exists: false,
        size: crate::sessions::codex::max_codex_archive_bytes(),
        modified_ns: 0,
        sample_hashes: Vec::new(),
        content_hash: [0; 32],
    }
}

impl RelatedFileFingerprint {
    fn from_path(suffix: String, path: &Path, mode: ContentHashMode) -> Option<Self> {
        let cached_path = CachedPath::from_path(path);
        match path.metadata() {
            Ok(_) => {
                let (size, modified_ns, sample_hashes, content_hash) =
                    file_fingerprint_parts(path, mode)?;
                Some(Self {
                    suffix,
                    path: cached_path,
                    exists: true,
                    size,
                    modified_ns,
                    sample_hashes,
                    content_hash,
                })
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Some(Self {
                suffix,
                path: cached_path,
                exists: false,
                size: 0,
                modified_ns: 0,
                sample_hashes: Vec::new(),
                content_hash: [0; 32],
            }),
            Err(_) => None,
        }
    }
}

/// The one related file an fx snapshot's cache identity carries. Kept as a
/// single helper so the checked set and the built set can never drift: a
/// mismatch in count alone is enough to make `related_fingerprint_metadata_matches`
/// report a miss on every scan.
fn fx_related_paths(path: &Path) -> Vec<(String, PathBuf)> {
    vec![(
        "session.json".to_string(),
        crate::sessions::fx::fx_session_meta_path(path),
    )]
}

fn cached_claude_parent_paths(cached: &SourceFingerprint) -> Vec<(String, PathBuf)> {
    claude_parent_paths_for_fingerprint(
        cached
            .related_files
            .iter()
            .filter(|related| {
                related.suffix.starts_with("parent-session-") && related.suffix.ends_with(".jsonl")
            })
            .map(|related| related.path.to_path_buf()),
    )
}

fn claude_parent_paths_for_fingerprint(
    paths: impl IntoIterator<Item = PathBuf>,
) -> Vec<(String, PathBuf)> {
    // Include an archive even when it is missing so compressing a parent
    // invalidates a child's cached attribution without a parser-version bump.
    paths
        .into_iter()
        .enumerate()
        .flat_map(|(index, plain)| {
            let archive = plain.with_extension("jsonl.zst");
            [
                (format!("parent-session-{index}.jsonl"), plain),
                (format!("parent-session-{index}.jsonl.zst"), archive),
            ]
        })
        .collect()
}

fn primary_fingerprint_matches(path: &Path, cached: &SourceFingerprint) -> Option<bool> {
    let (size, modified_ns) = metadata_signature(path).ok()?;
    if size != cached.size || modified_ns != cached.modified_ns {
        return Some(false);
    }
    Some(compute_sample_hashes(path, size)? == cached.sample_hashes)
}

fn metadata_signature(path: &Path) -> std::io::Result<(u64, u64)> {
    let metadata = path.metadata()?;
    let modified_ns = metadata
        .modified()?
        .duration_since(UNIX_EPOCH)
        .map_err(std::io::Error::other)?
        .as_nanos() as u64;
    Ok((metadata.len(), modified_ns))
}

fn related_fingerprint_metadata_matches(
    related_paths: &[(String, PathBuf)],
    cached: &SourceFingerprint,
) -> Option<bool> {
    related_fingerprint_metadata_matches_with_virtual(related_paths, None, cached)
}

fn related_fingerprint_metadata_matches_with_virtual(
    related_paths: &[(String, PathBuf)],
    virtual_related: Option<&RelatedFileFingerprint>,
    cached: &SourceFingerprint,
) -> Option<bool> {
    let expected_count = related_paths.len() + usize::from(virtual_related.is_some());
    if cached.related_files.len() != expected_count {
        return Some(false);
    }

    if let Some(expected_virtual) = virtual_related {
        let Some(actual) = cached
            .related_files
            .iter()
            .find(|related| related.suffix == expected_virtual.suffix)
        else {
            return Some(false);
        };
        if actual != expected_virtual {
            return Some(false);
        }
    }

    for (suffix, related_path) in related_paths {
        let Some(related) = cached
            .related_files
            .iter()
            .find(|related| related.suffix == *suffix)
        else {
            return Some(false);
        };
        if related.path != CachedPath::from_path(related_path) {
            return Some(false);
        }
        match metadata_signature(related_path) {
            Ok((size, modified_ns)) => {
                if !related.exists || related.size != size || related.modified_ns != modified_ns {
                    return Some(false);
                }
                if compute_sample_hashes(related_path, size)? != related.sample_hashes {
                    return Some(false);
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                if related.exists {
                    return Some(false);
                }
            }
            Err(_) => return None,
        }
    }

    Some(true)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct CodexIncrementalCache {
    pub state: CodexParseState,
    pub consumed_offset: u64,
    pub ends_with_newline: bool,
    pub prefix_hash: [u8; 32],
}

// Frozen positional Codex parser-14 state. Never replace this with the live
// parser type: bincode does not tolerate fields inserted into old payloads.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct LegacyCodexStateV14 {
    has_own_activity: bool,
    has_supported_usage: bool,
    has_own_synthetic_activity: bool,
    current_model: Option<String>,
    thread_service_tier: Option<String>,
    request_service_tier: Option<String>,
    current_turn_start_ms: Option<i64>,
    last_accepted_token_timestamp_ms: Option<i64>,
    previous_totals: Option<crate::sessions::codex::CodexTotals>,
    session_is_headless: bool,
    session_is_subagent: bool,
    session_is_guardian: bool,
    session_id_from_meta: Option<String>,
    session_forked_from_id: Option<String>,
    forked_child_session_id: Option<String>,
    forked_child_replay_session_id: Option<String>,
    session_provider: Option<String>,
    session_agent: Option<String>,
    session_workspace_key: Option<String>,
    session_workspace_label: Option<String>,
    forked_child_waiting_for_turn_context: bool,
    forked_child_inherited_baseline: Option<crate::sessions::codex::CodexTotals>,
    forked_child_inherited_reported_total: Option<i64>,
    pending_turn_start: bool,
    forked_child_task_started_turn_ids: std::collections::HashSet<String>,
    forked_child_is_user_fork: bool,
    session_owned_by_openclaw: bool,
    current_turn_id: Option<String>,
    turn_id_announced_by_task_started: bool,
    turn_coverage: crate::sessions::codex::CodexTurnCoverage,
}
impl From<LegacyCodexStateV14> for CodexParseState {
    fn from(state: LegacyCodexStateV14) -> Self {
        Self {
            has_own_activity: state.has_own_activity,
            has_supported_usage: state.has_supported_usage,
            saw_own_usage_event: false,
            pending_usage_fields: Default::default(),
            has_own_synthetic_activity: state.has_own_synthetic_activity,
            has_entered_review_mode: false,
            has_own_turn_context: true,
            current_model: state.current_model,
            thread_service_tier: state.thread_service_tier,
            request_service_tier: state.request_service_tier,
            current_turn_start_ms: state.current_turn_start_ms,
            last_accepted_token_timestamp_ms: state.last_accepted_token_timestamp_ms,
            previous_totals: state.previous_totals,
            session_is_headless: state.session_is_headless,
            session_is_subagent: state.session_is_subagent,
            session_is_guardian: state.session_is_guardian,
            session_id_from_meta: state.session_id_from_meta,
            session_forked_from_id: state.session_forked_from_id,
            forked_child_session_id: state.forked_child_session_id,
            forked_child_replay_session_id: state.forked_child_replay_session_id,
            session_provider: state.session_provider,
            session_agent: state.session_agent,
            headless_hint_model: None,
            headless_hint_provider: None,
            session_workspace_key: state.session_workspace_key,
            session_workspace_label: state.session_workspace_label,
            forked_child_waiting_for_turn_context: state.forked_child_waiting_for_turn_context,
            forked_child_inherited_baseline: state.forked_child_inherited_baseline,
            forked_child_inherited_reported_total: state.forked_child_inherited_reported_total,
            pending_turn_start: state.pending_turn_start,
            forked_child_task_started_turn_ids: state.forked_child_task_started_turn_ids,
            forked_child_is_user_fork: state.forked_child_is_user_fork,
            session_owned_by_openclaw: state.session_owned_by_openclaw,
            current_turn_id: state.current_turn_id,
            turn_id_announced_by_task_started: state.turn_id_announced_by_task_started,
            turn_coverage: state.turn_coverage,
            pending_usage_record: None,
            settled_usage_records: Default::default(),
            usage_event_ordinal: 0,
        }
    }
}
#[cfg(test)]
impl From<CodexParseState> for LegacyCodexStateV14 {
    fn from(state: CodexParseState) -> Self {
        Self {
            has_own_activity: state.has_own_activity,
            has_supported_usage: state.has_supported_usage,
            has_own_synthetic_activity: state.has_own_synthetic_activity,
            current_model: state.current_model,
            thread_service_tier: state.thread_service_tier,
            request_service_tier: state.request_service_tier,
            current_turn_start_ms: state.current_turn_start_ms,
            last_accepted_token_timestamp_ms: state.last_accepted_token_timestamp_ms,
            previous_totals: state.previous_totals,
            session_is_headless: state.session_is_headless,
            session_is_subagent: state.session_is_subagent,
            session_is_guardian: state.session_is_guardian,
            session_id_from_meta: state.session_id_from_meta,
            session_forked_from_id: state.session_forked_from_id,
            forked_child_session_id: state.forked_child_session_id,
            forked_child_replay_session_id: state.forked_child_replay_session_id,
            session_provider: state.session_provider,
            session_agent: state.session_agent,
            session_workspace_key: state.session_workspace_key,
            session_workspace_label: state.session_workspace_label,
            forked_child_waiting_for_turn_context: state.forked_child_waiting_for_turn_context,
            forked_child_inherited_baseline: state.forked_child_inherited_baseline,
            forked_child_inherited_reported_total: state.forked_child_inherited_reported_total,
            pending_turn_start: state.pending_turn_start,
            forked_child_task_started_turn_ids: state.forked_child_task_started_turn_ids,
            forked_child_is_user_fork: state.forked_child_is_user_fork,
            session_owned_by_openclaw: state.session_owned_by_openclaw,
            current_turn_id: state.current_turn_id,
            turn_id_announced_by_task_started: state.turn_id_announced_by_task_started,
            turn_coverage: state.turn_coverage,
        }
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
struct LegacyCodexIncrementalV14 {
    state: LegacyCodexStateV14,
    consumed_offset: u64,
    ends_with_newline: bool,
    prefix_hash: [u8; 32],
}
impl From<LegacyCodexIncrementalV14> for CodexIncrementalCache {
    fn from(cache: LegacyCodexIncrementalV14) -> Self {
        Self {
            state: cache.state.into(),
            consumed_offset: cache.consumed_offset,
            ends_with_newline: cache.ends_with_newline,
            prefix_hash: cache.prefix_hash,
        }
    }
}
#[cfg(test)]
impl From<CodexIncrementalCache> for LegacyCodexIncrementalV14 {
    fn from(cache: CodexIncrementalCache) -> Self {
        Self {
            state: cache.state.into(),
            consumed_offset: cache.consumed_offset,
            ends_with_newline: cache.ends_with_newline,
            prefix_hash: cache.prefix_hash,
        }
    }
}

// Frozen positional Codex parser-15 state. Never replace this with the live
// parser type: bincode does not tolerate fields inserted into old payloads.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct LegacyCodexStateV15 {
    has_own_activity: bool,
    has_supported_usage: bool,
    has_own_synthetic_activity: bool,
    current_model: Option<String>,
    thread_service_tier: Option<String>,
    request_service_tier: Option<String>,
    current_turn_start_ms: Option<i64>,
    last_accepted_token_timestamp_ms: Option<i64>,
    previous_totals: Option<crate::sessions::codex::CodexTotals>,
    session_is_headless: bool,
    session_is_subagent: bool,
    session_is_guardian: bool,
    session_id_from_meta: Option<String>,
    session_forked_from_id: Option<String>,
    forked_child_session_id: Option<String>,
    forked_child_replay_session_id: Option<String>,
    session_provider: Option<String>,
    session_agent: Option<String>,
    session_workspace_key: Option<String>,
    session_workspace_label: Option<String>,
    forked_child_waiting_for_turn_context: bool,
    forked_child_inherited_baseline: Option<crate::sessions::codex::CodexTotals>,
    forked_child_inherited_reported_total: Option<i64>,
    pending_turn_start: bool,
    forked_child_task_started_turn_ids: std::collections::HashSet<String>,
    forked_child_is_user_fork: bool,
    session_owned_by_openclaw: bool,
    current_turn_id: Option<String>,
    turn_id_announced_by_task_started: bool,
    usage_event_ordinal: u64,
    turn_coverage: crate::sessions::codex::CodexTurnCoverage,
}
impl From<LegacyCodexStateV15> for CodexParseState {
    fn from(state: LegacyCodexStateV15) -> Self {
        Self {
            has_own_activity: state.has_own_activity,
            has_supported_usage: state.has_supported_usage,
            saw_own_usage_event: false,
            pending_usage_fields: Default::default(),
            has_own_synthetic_activity: state.has_own_synthetic_activity,
            has_entered_review_mode: false,
            has_own_turn_context: true,
            current_model: state.current_model,
            thread_service_tier: state.thread_service_tier,
            request_service_tier: state.request_service_tier,
            current_turn_start_ms: state.current_turn_start_ms,
            last_accepted_token_timestamp_ms: state.last_accepted_token_timestamp_ms,
            previous_totals: state.previous_totals,
            session_is_headless: state.session_is_headless,
            session_is_subagent: state.session_is_subagent,
            session_is_guardian: state.session_is_guardian,
            session_id_from_meta: state.session_id_from_meta,
            session_forked_from_id: state.session_forked_from_id,
            forked_child_session_id: state.forked_child_session_id,
            forked_child_replay_session_id: state.forked_child_replay_session_id,
            session_provider: state.session_provider,
            session_agent: state.session_agent,
            headless_hint_model: None,
            headless_hint_provider: None,
            session_workspace_key: state.session_workspace_key,
            session_workspace_label: state.session_workspace_label,
            forked_child_waiting_for_turn_context: state.forked_child_waiting_for_turn_context,
            forked_child_inherited_baseline: state.forked_child_inherited_baseline,
            forked_child_inherited_reported_total: state.forked_child_inherited_reported_total,
            pending_turn_start: state.pending_turn_start,
            forked_child_task_started_turn_ids: state.forked_child_task_started_turn_ids,
            forked_child_is_user_fork: state.forked_child_is_user_fork,
            session_owned_by_openclaw: state.session_owned_by_openclaw,
            current_turn_id: state.current_turn_id,
            turn_id_announced_by_task_started: state.turn_id_announced_by_task_started,
            usage_event_ordinal: state.usage_event_ordinal,
            turn_coverage: state.turn_coverage,
            pending_usage_record: None,
            settled_usage_records: Default::default(),
        }
    }
}
#[cfg(test)]
impl From<CodexParseState> for LegacyCodexStateV15 {
    fn from(state: CodexParseState) -> Self {
        Self {
            has_own_activity: state.has_own_activity,
            has_supported_usage: state.has_supported_usage,
            has_own_synthetic_activity: state.has_own_synthetic_activity,
            current_model: state.current_model,
            thread_service_tier: state.thread_service_tier,
            request_service_tier: state.request_service_tier,
            current_turn_start_ms: state.current_turn_start_ms,
            last_accepted_token_timestamp_ms: state.last_accepted_token_timestamp_ms,
            previous_totals: state.previous_totals,
            session_is_headless: state.session_is_headless,
            session_is_subagent: state.session_is_subagent,
            session_is_guardian: state.session_is_guardian,
            session_id_from_meta: state.session_id_from_meta,
            session_forked_from_id: state.session_forked_from_id,
            forked_child_session_id: state.forked_child_session_id,
            forked_child_replay_session_id: state.forked_child_replay_session_id,
            session_provider: state.session_provider,
            session_agent: state.session_agent,
            session_workspace_key: state.session_workspace_key,
            session_workspace_label: state.session_workspace_label,
            forked_child_waiting_for_turn_context: state.forked_child_waiting_for_turn_context,
            forked_child_inherited_baseline: state.forked_child_inherited_baseline,
            forked_child_inherited_reported_total: state.forked_child_inherited_reported_total,
            pending_turn_start: state.pending_turn_start,
            forked_child_task_started_turn_ids: state.forked_child_task_started_turn_ids,
            forked_child_is_user_fork: state.forked_child_is_user_fork,
            session_owned_by_openclaw: state.session_owned_by_openclaw,
            current_turn_id: state.current_turn_id,
            turn_id_announced_by_task_started: state.turn_id_announced_by_task_started,
            usage_event_ordinal: state.usage_event_ordinal,
            turn_coverage: state.turn_coverage,
        }
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
struct LegacyCodexIncrementalV15 {
    state: LegacyCodexStateV15,
    consumed_offset: u64,
    ends_with_newline: bool,
    prefix_hash: [u8; 32],
}
impl From<LegacyCodexIncrementalV15> for CodexIncrementalCache {
    fn from(cache: LegacyCodexIncrementalV15) -> Self {
        Self {
            state: cache.state.into(),
            consumed_offset: cache.consumed_offset,
            ends_with_newline: cache.ends_with_newline,
            prefix_hash: cache.prefix_hash,
        }
    }
}
#[cfg(test)]
impl From<CodexIncrementalCache> for LegacyCodexIncrementalV15 {
    fn from(cache: CodexIncrementalCache) -> Self {
        Self {
            state: cache.state.into(),
            consumed_offset: cache.consumed_offset,
            ends_with_newline: cache.ends_with_newline,
            prefix_hash: cache.prefix_hash,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct LegacyCodexStateV19 {
    has_own_activity: bool,
    has_supported_usage: bool,
    has_own_synthetic_activity: bool,
    current_model: Option<String>,
    thread_service_tier: Option<String>,
    request_service_tier: Option<String>,
    current_turn_start_ms: Option<i64>,
    last_accepted_token_timestamp_ms: Option<i64>,
    previous_totals: Option<crate::sessions::codex::CodexTotals>,
    session_is_headless: bool,
    session_is_subagent: bool,
    session_is_guardian: bool,
    session_id_from_meta: Option<String>,
    session_forked_from_id: Option<String>,
    forked_child_session_id: Option<String>,
    forked_child_replay_session_id: Option<String>,
    session_provider: Option<String>,
    session_agent: Option<String>,
    session_workspace_key: Option<String>,
    session_workspace_label: Option<String>,
    forked_child_waiting_for_turn_context: bool,
    forked_child_inherited_baseline: Option<crate::sessions::codex::CodexTotals>,
    forked_child_inherited_reported_total: Option<i64>,
    pending_turn_start: bool,
    forked_child_task_started_turn_ids: std::collections::HashSet<String>,
    forked_child_is_user_fork: bool,
    session_owned_by_openclaw: bool,
    current_turn_id: Option<String>,
    turn_id_announced_by_task_started: bool,
    usage_event_ordinal: u64,
    turn_coverage: crate::sessions::codex::CodexTurnCoverage,
    pending_usage_record: Option<crate::sessions::codex::CodexPendingUsageRecord>,
    settled_usage_records: std::collections::VecDeque<crate::sessions::codex::CodexTotals>,
}

impl From<LegacyCodexStateV19> for CodexParseState {
    fn from(state: LegacyCodexStateV19) -> Self {
        Self {
            has_own_activity: state.has_own_activity,
            has_supported_usage: state.has_supported_usage,
            saw_own_usage_event: false,
            pending_usage_fields: state
                .pending_usage_record
                .as_ref()
                .map(|record| record.legacy_usage_fields())
                .unwrap_or_default(),
            has_own_synthetic_activity: state.has_own_synthetic_activity,
            current_model: state.current_model,
            thread_service_tier: state.thread_service_tier,
            request_service_tier: state.request_service_tier,
            current_turn_start_ms: state.current_turn_start_ms,
            last_accepted_token_timestamp_ms: state.last_accepted_token_timestamp_ms,
            previous_totals: state.previous_totals,
            session_is_headless: state.session_is_headless,
            session_is_subagent: state.session_is_subagent,
            session_is_guardian: state.session_is_guardian,
            session_id_from_meta: state.session_id_from_meta,
            session_forked_from_id: state.session_forked_from_id,
            forked_child_session_id: state.forked_child_session_id,
            forked_child_replay_session_id: state.forked_child_replay_session_id,
            session_provider: state.session_provider,
            session_agent: state.session_agent,
            headless_hint_model: None,
            headless_hint_provider: None,
            session_workspace_key: state.session_workspace_key,
            session_workspace_label: state.session_workspace_label,
            forked_child_waiting_for_turn_context: state.forked_child_waiting_for_turn_context,
            forked_child_inherited_baseline: state.forked_child_inherited_baseline,
            forked_child_inherited_reported_total: state.forked_child_inherited_reported_total,
            pending_turn_start: state.pending_turn_start,
            forked_child_task_started_turn_ids: state.forked_child_task_started_turn_ids,
            forked_child_is_user_fork: state.forked_child_is_user_fork,
            session_owned_by_openclaw: state.session_owned_by_openclaw,
            current_turn_id: state.current_turn_id,
            turn_id_announced_by_task_started: state.turn_id_announced_by_task_started,
            usage_event_ordinal: state.usage_event_ordinal,
            turn_coverage: state.turn_coverage,
            pending_usage_record: state.pending_usage_record,
            settled_usage_records: state.settled_usage_records,
            has_entered_review_mode: false,
            has_own_turn_context: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct LegacyCodexIncrementalV19 {
    state: LegacyCodexStateV19,
    consumed_offset: u64,
    ends_with_newline: bool,
    prefix_hash: [u8; 32],
}

impl From<LegacyCodexIncrementalV19> for CodexIncrementalCache {
    fn from(cache: LegacyCodexIncrementalV19) -> Self {
        Self {
            state: cache.state.into(),
            consumed_offset: cache.consumed_offset,
            ends_with_newline: cache.ends_with_newline,
            prefix_hash: cache.prefix_hash,
        }
    }
}

#[cfg(test)]
impl From<CodexParseState> for LegacyCodexStateV19 {
    fn from(state: CodexParseState) -> Self {
        Self {
            has_own_activity: state.has_own_activity,
            has_supported_usage: state.has_supported_usage,
            has_own_synthetic_activity: state.has_own_synthetic_activity,
            current_model: state.current_model,
            thread_service_tier: state.thread_service_tier,
            request_service_tier: state.request_service_tier,
            current_turn_start_ms: state.current_turn_start_ms,
            last_accepted_token_timestamp_ms: state.last_accepted_token_timestamp_ms,
            previous_totals: state.previous_totals,
            session_is_headless: state.session_is_headless,
            session_is_subagent: state.session_is_subagent,
            session_is_guardian: state.session_is_guardian,
            session_id_from_meta: state.session_id_from_meta,
            session_forked_from_id: state.session_forked_from_id,
            forked_child_session_id: state.forked_child_session_id,
            forked_child_replay_session_id: state.forked_child_replay_session_id,
            session_provider: state.session_provider,
            session_agent: state.session_agent,
            session_workspace_key: state.session_workspace_key,
            session_workspace_label: state.session_workspace_label,
            forked_child_waiting_for_turn_context: state.forked_child_waiting_for_turn_context,
            forked_child_inherited_baseline: state.forked_child_inherited_baseline,
            forked_child_inherited_reported_total: state.forked_child_inherited_reported_total,
            pending_turn_start: state.pending_turn_start,
            forked_child_task_started_turn_ids: state.forked_child_task_started_turn_ids,
            forked_child_is_user_fork: state.forked_child_is_user_fork,
            session_owned_by_openclaw: state.session_owned_by_openclaw,
            current_turn_id: state.current_turn_id,
            turn_id_announced_by_task_started: state.turn_id_announced_by_task_started,
            usage_event_ordinal: state.usage_event_ordinal,
            turn_coverage: state.turn_coverage,
            pending_usage_record: state.pending_usage_record,
            settled_usage_records: state.settled_usage_records,
        }
    }
}

#[cfg(test)]
impl From<CodexIncrementalCache> for LegacyCodexIncrementalV19 {
    fn from(cache: CodexIncrementalCache) -> Self {
        Self {
            state: cache.state.into(),
            consumed_offset: cache.consumed_offset,
            ends_with_newline: cache.ends_with_newline,
            prefix_hash: cache.prefix_hash,
        }
    }
}

#[cfg(unix)]
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub(crate) struct CachedPath(Vec<u8>);

#[cfg(unix)]
impl CachedPath {
    pub(crate) fn from_path(path: &Path) -> Self {
        use std::os::unix::ffi::OsStrExt;

        Self(path.as_os_str().as_bytes().to_vec())
    }

    pub(crate) fn to_path_buf(&self) -> PathBuf {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;

        PathBuf::from(OsString::from_vec(self.0.clone()))
    }

    fn update_digest(&self, hasher: &mut Sha256) {
        hasher.update(&self.0);
    }
}

/// `/` and `\` as UTF-16 code units, and the `\\?\` verbatim prefix.
#[cfg(windows)]
const FORWARD_SLASH_UTF16: u16 = b'/' as u16;
#[cfg(windows)]
const BACKSLASH_UTF16: u16 = b'\\' as u16;
#[cfg(windows)]
const VERBATIM_PREFIX_UTF16: [u16; 4] = [
    BACKSLASH_UTF16,
    BACKSLASH_UTF16,
    b'?' as u16,
    BACKSLASH_UTF16,
];

/// The stored spelling is kept verbatim so [`CachedPath::to_path_buf`] hands
/// back exactly the path that was cached, but *identity* — equality, hashing
/// and the shard digest — folds `/` into `\` first. See [`CachedPath::
/// identity_units`] for why.
#[cfg(windows)]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct CachedPath(Vec<u16>);

#[cfg(windows)]
impl CachedPath {
    pub(crate) fn from_path(path: &Path) -> Self {
        use std::os::windows::ffi::OsStrExt;

        Self(path.as_os_str().encode_wide().collect())
    }

    pub(crate) fn to_path_buf(&self) -> PathBuf {
        use std::ffi::OsString;
        use std::os::windows::ffi::OsStringExt;

        PathBuf::from(OsString::from_wide(&self.0))
    }

    /// The code units this path is *identified* by: the stored ones, with `/`
    /// folded to `\`.
    ///
    /// On Windows both characters are directory separators, so `C:\a/b\f.jsonl`
    /// and `C:\a\b\f.jsonl` name one file — and a scan produces both spellings
    /// for that one file. `ClientDef::resolve_path` assembles every scan root by
    /// string concatenation (`format!("{root}/{relative}")`), so the root half
    /// carries forward slashes, while `WalkDir` appends each child below it with
    /// the platform separator. Hashing the units as written therefore gave one
    /// file two cache keys.
    ///
    /// That is not only a test artifact. `tokscale --home C:/Users/me` and a
    /// default run (where `dirs` yields `C:\Users\me`) disagree on every key, so
    /// neither run can ever read the other's entries: the cache stays cold and
    /// the shards accumulate a duplicate copy of every file. Git Bash and MSYS2
    /// export `HOME` with forward slashes, so this is reachable without anyone
    /// typing an unusual path.
    ///
    /// Paths in the verbatim namespace are exempt. After `\\?\` the object
    /// manager performs no translation at all, so `/` there is an ordinary
    /// character in a name rather than a separator, and folding it would merge
    /// two genuinely different paths.
    ///
    /// Case is deliberately *not* folded. Windows filesystems are usually but
    /// not always case-insensitive — NTFS supports per-directory sensitivity —
    /// so folding case could merge two real files. Separator folding has no such
    /// exception outside the verbatim namespace, which is why only it is safe.
    fn identity_units(&self) -> impl Iterator<Item = u16> + '_ {
        let verbatim = self.0.starts_with(&VERBATIM_PREFIX_UTF16);
        self.0.iter().map(move |unit| {
            if !verbatim && *unit == FORWARD_SLASH_UTF16 {
                BACKSLASH_UTF16
            } else {
                *unit
            }
        })
    }

    fn update_digest(&self, hasher: &mut Sha256) {
        for code_unit in self.identity_units() {
            hasher.update(code_unit.to_le_bytes());
        }
    }
}

#[cfg(windows)]
impl PartialEq for CachedPath {
    fn eq(&self, other: &Self) -> bool {
        self.identity_units().eq(other.identity_units())
    }
}

#[cfg(windows)]
impl Eq for CachedPath {}

#[cfg(windows)]
impl std::hash::Hash for CachedPath {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        // Length first, mirroring the `Vec<u16>` derive this replaces. Folding
        // `/` to `\` never changes the length, so this stays consistent with
        // the `PartialEq` above.
        state.write_usize(self.0.len());
        for code_unit in self.identity_units() {
            state.write_u16(code_unit);
        }
    }
}

#[cfg(not(any(unix, windows)))]
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub(crate) struct CachedPath(String);

#[cfg(not(any(unix, windows)))]
impl CachedPath {
    pub(crate) fn from_path(path: &Path) -> Self {
        Self(path.to_string_lossy().into_owned())
    }

    pub(crate) fn to_path_buf(&self) -> PathBuf {
        PathBuf::from(&self.0)
    }

    fn update_digest(&self, hasher: &mut Sha256) {
        hasher.update(self.0.as_bytes());
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct CacheIdentity {
    namespace: &'static str,
    parser_version: u32,
}

impl CacheIdentity {
    pub(crate) fn for_client(client: ClientId) -> Self {
        Self {
            namespace: client.as_str(),
            parser_version: parser_version(client),
        }
    }

    /// The identity a client's entries were cached under before a parser
    /// version bump, so tests can seed a stale cache and assert the running
    /// identity no longer serves it.
    #[cfg(test)]
    pub(crate) fn for_client_at_version(client: ClientId, version: u32) -> Self {
        Self {
            namespace: client.as_str(),
            parser_version: version,
        }
    }

    pub(crate) const fn synthetic() -> Self {
        Self {
            namespace: "synthetic",
            parser_version: 1,
        }
    }

    pub(crate) const fn zed_observed() -> Self {
        Self {
            namespace: "zed-observed",
            parser_version: 1,
        }
    }

    fn current_for_namespace(namespace: &str) -> Option<Self> {
        if namespace == Self::zed_observed().namespace {
            return Some(Self::zed_observed());
        }
        if namespace == "synthetic" {
            return Some(Self::synthetic());
        }
        ClientId::from_str(namespace).map(Self::for_client)
    }

    #[cfg(test)]
    fn all() -> impl Iterator<Item = Self> {
        ClientId::iter()
            .map(Self::for_client)
            .chain(std::iter::once(Self::synthetic()))
    }
}

/// One value identifying the parser generation of every client at once.
///
/// Derived caches store this so a `parser_version` bump invalidates them too.
/// The source cache versions each client independently, but anything folded on
/// top of it -- the TUI aggregate cache -- mixes all clients into one set of
/// totals, so it cannot say which client a given number came from and has to
/// rebuild whenever any of them changes.
///
/// Deliberately covers `ClientId::ALL` rather than only the enabled set. A
/// derived cache that reads this is rebuilt in the background anyway (see
/// `decide_initial_data`), so an unnecessary rebuild costs one first paint,
/// while a missed one shows numbers we already know are wrong. Reordering
/// `define_clients!` also changes the value; that is the same cheap trade.
///
/// FNV-1a rather than `DefaultHasher`: this value is persisted, and
/// `DefaultHasher`'s output is explicitly not stable across Rust releases.
pub fn parser_generation() -> u64 {
    parser_generation_for_versions(
        ClientId::ALL.iter().copied().map(parser_version),
        CLAUDE_RETAINED_PARSE_GENERATION,
        Some(CacheIdentity::zed_observed().parser_version),
    )
}

// Keep the inputs separate so regression fixtures can freeze the source-parser
// roster without unrelated parser bumps masking a derived-cache invalidation.
fn parser_generation_for_versions(
    versions: impl IntoIterator<Item = u32>,
    claude_retained_generation: u32,
    zed_observed_generation: Option<u32>,
) -> u64 {
    const FNV_OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
    const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;

    let mut acc = FNV_OFFSET_BASIS;
    for version in versions {
        for byte in version.to_le_bytes() {
            acc ^= u64::from(byte);
            acc = acc.wrapping_mul(FNV_PRIME);
        }
    }
    // Claude's retention-preserving rebuilds do not bump its source-cache
    // version: doing so would discard compacted history. Derived totals must
    // still refresh when those live transcripts are reparsed.
    for byte in claude_retained_generation.to_le_bytes() {
        acc ^= u64::from(byte);
        acc = acc.wrapping_mul(FNV_PRIME);
    }
    // Desktop adds live cache balances to Claude's existing transcript lane.
    // Invalidate derived totals without discarding retained transcript history.
    acc ^= 2; // Claude Desktop parser generation: preserve full request identities
    acc = acc.wrapping_mul(FNV_PRIME);
    // The Magpie overlay changes derived attribution, not source-cache rows.
    acc ^= 1;
    acc = acc.wrapping_mul(FNV_PRIME);
    // Model-name folding (#1603) changes derived grouping keys, not
    // source-cache rows. Without a bump, warm aggregate caches replay
    // pre-fold split rows until an unrelated parser bump.
    acc ^= 1;
    acc = acc.wrapping_mul(FNV_PRIME);
    // Zed local reports gain observed usage without changing the source parser.
    if let Some(generation) = zed_observed_generation {
        for byte in generation.to_le_bytes() {
            acc ^= u64::from(byte);
            acc = acc.wrapping_mul(FNV_PRIME);
        }
    }
    acc
}

/// A family of clients whose caches must invalidate together because they
/// read the same source format through one shared parser driver, plus the
/// driver base version every member derives from.
///
/// This roster is the single source of truth for cache-relevant parser
/// sharing: `parser_version()` reads each member's version from its
/// family's base through [`shared_family_version`], so a client cannot
/// join a family without its version moving with the base, cannot be
/// re-versioned independently while it is rostered, and cannot be dropped
/// from the roster without `parser_version()` failing loudly on the
/// client's next lookup. The tests pin the exact membership and offsets,
/// so any edit here is a deliberate, reviewed change.
struct SharedParserFamily {
    /// Short format-driver name, used in assertion messages.
    name: &'static str,
    /// The driver module's base parser version. A parse change in the
    /// shared driver bumps this constant and moves every member at once.
    base: u32,
    /// `(client, offset)` pairs. The client's cache version is
    /// `base + offset`; the offset preserves the client's independent
    /// invalidation history so joining a family never renumbers live
    /// caches.
    members: &'static [(ClientId, u32)],
}

/// Clients that delegate to the *same parser code* rather than owning an
/// independent parser. Cross-cutting leaf helpers (`sessions/utils.rs`,
/// `pi::has_replacement_character`) are used by many otherwise-unrelated
/// parsers; a behavioral change to one of those must bump each affected
/// client individually and is deliberately not modeled as a family.
///
/// Residual risk this roster does not close: a *new* client that delegates
/// to an existing shared driver but is given an independent literal arm in
/// `parser_version()` and left out of this roster is not detected here. The
/// exhaustive match and the `ClientId::ALL` bisection only enforce that
/// every client is classified, not that a shared delegate is rostered, and
/// tying the two together would require routing and versioning to consume
/// one descriptor. When adding a client that reuses an existing parser,
/// roster it in the matching family; that pairing is a code-review
/// responsibility.
const SHARED_PARSER_FAMILIES: &[SharedParserFamily] = &[
    SharedParserFamily {
        // Antigravity CLI and IDE extension conversation databases use the
        // same gen_metadata parser in `sessions/antigravity_cli.rs`.
        name: "antigravity generation database",
        base: crate::sessions::antigravity_cli::ANTIGRAVITY_DB_PARSER_BASE_VERSION,
        members: &[
            // CLI v4 includes isolated Orca homes and reconciles copied generations.
            (ClientId::AntigravityCli, 1),
            (ClientId::AntigravityExtension, 0),
        ],
    },
    SharedParserFamily {
        // Pi, Kimchi, Omp, and Senpi delegate to the pi-format parser in
        // `sessions/pi.rs`; Prime Agent rides on it through
        // `parse_pi_format_rlm_file_with_observer` (#1195, #1288).
        name: "pi-format",
        base: crate::sessions::pi::PI_FORMAT_PARSER_BASE_VERSION,
        members: &[
            // +1: Pi subagent sessions now derive agent attribution from
            // session_info names; version-1 caches carry those messages
            // without agent metadata.
            // +1 more: Pi now counts the billed operations that are not
            // assistant replies (`compaction`, `branch_summary`, `usage`,
            // `toolResult`), which version-6 caches omit entirely.
            // +1 more: use ordinary Pi session_info names as display titles.
            // +1 more: capture provider-reported ChatGPT subscription reply costs.
            // +1 more: also capture them under Pi's `openai-codex` provider id.
            // +1 more: treat a zero subscription reply cost with billed tokens as missing.
            (ClientId::Pi, 7),
            // +1: Kimchi's Pi-compatible messages now carry stable
            // namespaced deduplication keys.
            // +1 more: billed operations, as for Pi. The shared base did not
            // move because Prime Agent rides on the same parser with
            // `count_operations` off and its own caches are unaffected.
            (ClientId::Kimchi, 2),
            // +1: Standard Pi/OMP/Senpi parser now emits cross-session
            // namespaced dedup keys (same behavior as Kimchi/Prime).
            // +1 more: billed operations, as for Pi.
            // +1 more: Omp requires verified stopReason completion before
            // emitting response dedup keys eligible for Magpie attribution (#1585).
            // +1 more: Omp subagents carry the agent named on `session_init`.
            (ClientId::Omp, 4),
            // +1: capture provider-reported ChatGPT subscription reply costs.
            // +1 more: also capture them under Pi's `openai-codex` provider id.
            // +1 more: treat a zero subscription reply cost with billed tokens as missing.
            (ClientId::Senpi, 5),
            (ClientId::Proma, 0),
            // +3 for Prime Agent's independent history. v1->v2 strips a
            // leading BOM and recovers records containing undecodable
            // bytes; its accounting scan also continues past those records
            // instead of truncating and misaligning message indices. The
            // bump intentionally forces a full re-decode and
            // accounting/matching rebuild; it makes the legacy v4
            // accounting-backfill path unreachable for live caches, but
            // avoids mixing v1 cached messages with v2 scans. Without the
            // bump, malformed-line loss could be mistaken for complete
            // accounting rather than a truncated source. v2->v3 rejects
            // damaged lineage and usage structural keys before
            // reconciliation bookkeeping. v3->v4 rejects damaged lineage
            // values and matching-critical child timestamps while
            // preserving unrelated damaged usage extensions. v4->v5: the
            // cached accounting layout gained the 1-hour cache-write bucket.
            (ClientId::PrimeAgent, 4),
        ],
    },
    SharedParserFamily {
        // Roo Code, Kilo Code, and Cline forked one task-log format and
        // all parse it through `roocode::parse_roo_kilo_file`. Roo Code
        // and Kilo Code parse task logs *only* through that helper and
        // carry no independent invalidation history.
        name: "roo/kilo task log",
        base: crate::sessions::roocode::ROO_KILO_TASK_LOG_PARSER_BASE_VERSION,
        members: &[
            (ClientId::RooCode, 0),
            (ClientId::KiloCode, 0),
            // +3 for Cline's independent history. v1->v2: standalone Cline
            // messages subtract cache buckets from gross input tokens,
            // reject non-finite costs, and preserve zero-cost reports.
            // v2->v3: content-aware Cline CLI turn-start classification
            // now recognizes user tool-result records as continuations
            // instead of beginning a new turn, so cached turns must be
            // reparsed.
            // v4->v5: clamp CLI input after signed cache subtraction so warm
            // sources cannot replay negative tokens into submission totals.
            // v6->v7: billing evidence inherited from the CLI session manifest
            // is labelled session-level instead of record-level (the shared
            // base's overlap fix moved v5 to v6 in the same release).
            (ClientId::Cline, 4),
        ],
    },
    SharedParserFamily {
        // OpenCode, MiMo Code, and Kilo read their SQLite stores through
        // the shared `opencode_schema` driver (Kilo with Kilo-specific
        // policy in `OpenCodeSchemaConfig::kilo`).
        name: "opencode schema",
        base: crate::sessions::opencode_schema::OPENCODE_SCHEMA_PARSER_BASE_VERSION,
        members: &[
            // +3 for OpenCode's independent history. v1 -> v2: the parser
            // now prefers `session_v2` metadata over the legacy `session`
            // join for workspace and title; a database that carries both
            // tables is byte-identical before and after, so only the bump
            // discards entries still holding the old attribution.
            // v2 -> v3: id-less legacy JSON messages now carry a canonical
            // path-scoped key instead of a globally colliding filename
            // stem; the source bytes and fingerprint do not change, so
            // invalidate cached v2 rows to make same-named files in
            // different sessions survive (#1198).
            // v3 -> v4: invalidate warm aggregates for Orca-managed account discovery.
            (ClientId::OpenCode, 3),
            // +2 for MiMo Code's independent history. v1 retained MiMo's
            // embedded `cost` value but did not preserve its
            // provider-reported provenance; reparse cached rows so strict
            // submit validation does not reject valid unknown-model MiMo
            // usage offline. v2->v3: duplicate merging now upgrades the
            // retained row when a later copy carries an explicit cost,
            // including zero. v3->v4: Xiaomi MiMo AI desktop sessions share
            // the same mimocode SQLite store and are re-stamped as
            // `micode-desktop` when `session.version` starts with `desktop-`;
            // warm v3 entries still label every row `micode`.
            // Desktop and CLI parse through the same `parse_micode_sqlite`
            // entrypoint and therefore share MiMo Code's invalidation history.
            // v5->v6: deduplicate forked history across desktop/CLI surfaces
            // while retaining the original call's surface attribution.
            (ClientId::MiMoCode, 5),
            (ClientId::MiMoDesktop, 5),
            // +1 for Kilo's independent history. v1->v2: assistant rows the
            // Kilo CLI migrated from the VS Code extension (`providerID` and
            // `modelID` both `"legacy"`, zero usage, `ses_migrated_*` session)
            // are no longer emitted. Kilo's SQLite store is read directly
            // rather than through a per-source cache entry, so what this bump
            // retires is the source-agnostic aggregate cache that
            // `parser_generation()` keys: without it a warm aggregate would
            // keep replaying totals that counted those rows as a "legacy"
            // model.
            (ClientId::Kilo, 1),
        ],
    },
    SharedParserFamily {
        // CodeBuddy and WorkBuddy parse their detailed JSONL transcripts
        // and extension logs through the shared `tencent_buddy` module.
        // WorkBuddy's JSONL copy detection has its own cache version.
        // v4 adds copy keys, v5 preserves keys from overlapped records.
        name: "tencent buddy",
        base: crate::sessions::tencent_buddy::TENCENT_BUDDY_PARSER_BASE_VERSION,
        members: &[(ClientId::CodeBuddy, 0), (ClientId::WorkBuddy, 2)],
    },
    SharedParserFamily {
        // Codebuff and Freebuff read the same `chat-messages.json` shape;
        // Freebuff extracts usage through `codebuff.rs` helpers. Neither
        // carries independent invalidation history.
        name: "codebuff chat",
        base: crate::sessions::codebuff::CODEBUFF_CHAT_PARSER_BASE_VERSION,
        members: &[(ClientId::Codebuff, 0), (ClientId::Freebuff, 0)],
    },
];

/// Versions a shared-family member as its family's driver base plus the
/// member's declared offset. Returns `None` for clients that own an
/// independent parser and are versioned by an explicit `parser_version()`
/// arm.
fn shared_family_version(client: ClientId) -> Option<u32> {
    let mut matches = SHARED_PARSER_FAMILIES.iter().filter_map(|family| {
        family
            .members
            .iter()
            .find(|entry| entry.0 == client)
            .map(|entry| (family.name, family.base + entry.1))
    });
    let first = matches.next();
    debug_assert!(
        matches.next().is_none(),
        "{client:?} is declared in two shared-parser families"
    );
    first.map(|(_, version)| version)
}

fn parser_version(client: ClientId) -> u32 {
    // Shared-family members are versioned by the roster alone: their
    // version is their family's base plus their declared offset, so a
    // driver change that bumps the base moves the whole family at once.
    if let Some(version) = shared_family_version(client) {
        return version;
    }
    match client {
        // v1->v2 (#1769): Aside migrated sessions from messages.jsonl into
        // bayside.sqlite; bump so warm TUI aggregate caches rescan.
        ClientId::Aside => 2,
        // v1->v2 (#1285): compressed OpenClaw archives were scanned as plain
        // JSONL and cached as empty. Their bytes do not change when decoding is
        // fixed, so only the parser version can retire those entries.
        // v2->v3 (#1278): OpenClaw messages now carry a stable dedup key built
        // from the event (`openclaw:<event id>:<timestamp>:<input>:<output>`,
        // or `openclaw:codex-mirror:<thread>:<turn>:…` for a row that mirrors a
        // Codex app-server turn) that lets a transcript migrated into the
        // per-agent SQLite store collapse against its retained legacy JSONL
        // copy, and lets the lane match a mirror row to the rollout's record of
        // its turn. Entries below v3 have no key, so a warm JSONL entry would
        // count beside the SQLite rows for the same events. `reasoningTokens`
        // is also split out of `output` now.
        // v3->v4 (#1293): compaction checkpoint snapshots are no longer scan
        // sources. Source-cache entries cannot be reached once discovery omits
        // them, but parser_generation must change so the source-agnostic TUI
        // aggregate cache cannot replay totals that included those snapshots.
        // v4->v5 (#1299): legacy JSONL `openclaw doctor` archived unreferenced
        // (`session-sqlite-import-archive/archive-tier.<session id>.jsonl…`)
        // now reports the session id behind the archive key instead of the
        // archived spelling. The doctor never writes to those files again, so
        // their fingerprints stay valid and a warm v4 entry would keep serving
        // `archive-tier.<id>` sessions without the parser ever running.
        // v5->v6 (#1298): legacy per-agent `cli-auth/codex/<profile>` homes
        // are Codex rollouts OpenClaw owns, rather than OpenClaw transcripts.
        // Their bytes are unchanged, so v5's cached empty transcript result
        // must not survive the new path classification.
        // v6->v7: SQLite rows with NULL event_json hold zstd payloads. Older
        // scans cached only the plain rows, even when the store never changed.
        // v7->v8: mutable session-window routing remains attribution-only;
        // transcript events now carry billing identity only from time-bound
        // message/model-change evidence.
        // v8->v9: include identity/zstd SQL transcript archives.
        // v9->v10: invalidate TUI aggregates built before OpenClaw reported titles.
        ClientId::OpenClaw => 10,
        // These clients accumulated parser-only invalidations under the old
        // global schema. Their independent counters start from those histories
        // so future changes have an obvious local version to increment.
        // v6->v7: `reasoning_output_tokens` is a subset of `output_tokens`, so
        // it is now subtracted out of the output bucket instead of being
        // carried in both. Without this bump an existing cache keeps replaying
        // pre-split rows, and those sessions stay double-priced while looking
        // fixed.
        // v7->v8: rollouts whose `session_meta.originator` is OpenClaw now
        // leave the parser tagged `client = "openclaw"` and keyed by the Codex
        // thread id, so the openclaw lane can own them. A v7 entry for such a
        // file holds them tagged `codex` and would keep counting them there,
        // beside OpenClaw's own rows. The cached parse state also records
        // which turns the rollout emitted usage for (`turn_coverage`), which
        // the openclaw lane matches OpenClaw's per-turn mirror rows against;
        // an entry without it would let a mirror row count beside the
        // rollout's own record of the same turn.
        // v8->v9: agent attribution no longer carries the per-thread random
        // `agent_nickname`; messages bucket into "Codex" / "Codex Subagent" /
        // "Codex Guardian" / "Codex Headless", and the cached parse state gained
        // `session_is_subagent` and `session_is_guardian`. A v8 entry would keep
        // replaying one Agents row per nickname (or no agent at all), and its
        // parse state predates the new layout.
        // v9->v10 (#1361, pre-allocated in the cross-PR union): Codex retains
        // the actual service tier on each usage row and applies OpenAI's Fast
        // mode pricing premium. The number was reserved ahead of that change
        // so it could land without another bump.
        // v10->v11: standalone `task_started` events reset duration anchors so
        // resumed turns cannot inherit the idle gap from a previous turn.
        // v11->v12: retain own-activity and supported-usage flags so a warm
        // scan can diagnose active rollouts with no ledger, including zero
        // counters and appended usage that clears the diagnostic.
        // v12->v13: also retain gateway activity for Synthetic-only scans.
        // v13->v14: support zstd-compressed transcripts (`.jsonl.zst`) in
        // Codex sessions and archives.
        // v14->v15: assign stable cross-copy dedup keys to usage rows that use
        // the file-mtime fallback timestamp, and persist their event ordinal.
        // v15->v16: count token_usage_record rows that no token_count confirms,
        // including context compaction requests, and retain the pending/settled
        // record state needed to do so.
        // v16->v17: safely skip oversized JSONL records while retaining later
        // usage in large compressed rollouts. v16 cache entries predate this
        // bounded parser behavior and must be reparsed.
        // v17->v18: settle pending token_usage_record rows when turn_aborted or
        // task_complete ends their turn. Completed v17 rollouts keep the same
        // fingerprint, so their undercounted entries must be reparsed.
        // v18->v19: OpenCodex Responses combo attribution changes Codex's
        // reported model/provider identity without changing token totals.
        // The decoded archive limit remains an exact cache fingerprint marker.
        // v19->v20: a `codex review` parent rollout (an own `EnteredReviewMode`
        // item and no own `turn_context`) no longer counts as missing usage.
        // The parse state gained `has_entered_review_mode` and
        // `has_own_turn_context`. A finished review never rewrites its parent,
        // so a warm v19 entry would keep reporting it without the parser running.
        // v20->v21: preserve exact token_count response evidence across scans.
        // v21->v22: apply recorded model/provider hints in headless captures.
        ClientId::Codex => 22,
        // v4->v5: jcode's assistant-message timestamp is now back-calculated
        // to the turn start (timestamp - tool_duration_ms) instead of using
        // the recorded (end-anchored) timestamp directly. Follow-up to #890.
        // v5->v6: OpenAI-style Jcode usage now removes cache-read overlap from
        // input_tokens before pricing and aggregation.
        // v6->v7: snapshot and journal message arrays are now parsed
        // leniently (a single wrong-typed token_usage no longer drops the
        // whole session or its journal line), and a journal replay of an
        // already-seen user message id no longer re-arms pending_turn_start
        // and mints a spurious turn.
        // v7->v8: mutable snapshot routes no longer identify historical billing.
        ClientId::Jcode => 8,
        // v5->v6: merge same-dedup-key Copilot spans before emitting messages.
        // v6->v7: all-zero trace/span ids (the W3C sentinel for "no recording
        // span context") are now treated as absent instead of as a real,
        // shared identity, and a valid span_id alone (no trace_id) is now a
        // stable dedup key instead of falling through to the line-index key.
        // v7->v8: stabilize duplicate agent attribution and partial timing boundaries.
        // v8->v9: chatSessions v3 kind-1 incremental updates are now applied
        // when reconstructing VS Code Copilot Chat requests; v8 aggregates
        // carry those sessions as zero-token.
        // v9->v10: scope OTEL line-ordinal fallback keys to their source file
        // before merging stable snapshots across files.
        // v10->v11: also scope span-id-only OTEL records to their source file;
        // unchanged v10 sources must not replay the old globally shared keys.
        // v11->v12: retain missing-vs-populated attribution across rotations.
        // v12->v13: attribute OTEL usage to workspaces.
        // v13->v14: record whether OTEL has the input counts needed for cache hit rate.
        // v14->v15: recover cache hit rates from complete duplicate OTEL snapshots.
        // v15->v16: subtract inclusive reasoning_tokens from output_tokens in
        // Copilot session-store.db and session-state events so reasoning tokens are
        // not double-counted.
        ClientId::Copilot => 17,
        // Devin CLI v1 could stop at a malformed chat_message. v2->v3:
        // message timestamp is now back-calculated to the turn start
        // (created_at - total_time_ms) instead of the recorded (end-anchored)
        // created_at. Follow-up to #890. v3->v4 deduplicates CLI copies by
        // request_id instead of database row id. v4->v5 entries switch to the
        // message_nodes row-stats fingerprint, which file-metadata entries
        // cannot drive — they take one cold scan to acquire the new mark.
        // v5->v6 retires the row-stats cache: in-place usage edits and parent
        // changes could leave stale rows even when those statistics matched.
        // Rebuild once using the DB+WAL fingerprint and full-snapshot parser.
        // v6->v7 also treats malformed assistant JSON as an incomplete read;
        // v6 could cache a valid prefix while silently skipping corrupt rows.
        // v7->v8 rejects composite Fusion routing profiles (`fusion-*`) as
        // session-level fallback models and adds per-session `log.jsonl` stores.
        ClientId::DevinCli => 8,
        // Desktop v1 parsed a non-ACP shape and did not track its CLI title
        // lookup; its timestamp handling is unaffected by the #890 follow-up.
        // v2->v3 rejects Fusion routing profiles as models, indexes CLI
        // `sessions/*/meta.json` lookups, and parses SQLite `acp-messages/*.db`
        // stores alongside legacy NDJSON streams.
        // v3->v4 bounds cachedReadTokens to inputTokens in ACP usage_update
        // subtraction so negative input counts cannot persist across rescans.
        ClientId::DevinDesktop => 4,
        // WARNING — bumping this discards data that is not recoverable by
        // re-parsing. Claude Code rewrites a transcript in place on
        // resume/compact, and since #994 a Claude entry deliberately carries
        // assistant turns the live file no longer contains (see
        // `HistoryRetention::RetainObserved`). A bump drops every entry, and
        // the cold rebuild that follows sees only the compacted file — so it
        // silently retires those turns from every user's totals and
        // reintroduces the exact drift #994 reported. Bumping for a real
        // parser change is still correct; do it knowing the cost, and prefer
        // a fix that does not need one.
        ClientId::Claude => 2,
        // Junie's usage-event timestamp is now back-calculated to the call
        // start (timestampMs - usage.time) instead of the recorded
        // (end-anchored) timestampMs. Follow-up to #890. v2->v3: preserve
        // provider-reported cost provenance, including explicit zeroes, so
        // strict submission does not reject valid cached unknown-model usage.
        ClientId::Junie => 3,
        // zcode's model_usage timestamp now prefers `started_at` over
        // `completed_at`. Follow-up to #890. v2->v3: rows with a NULL
        // `started_at` now back-calculate `completed_at - duration_ms`
        // instead of staying end-anchored at `completed_at`, and
        // `is_turn_start` is now assigned to the earliest-STARTED request
        // per turn instead of the first one seen in completed_at order.
        // Second-round follow-up to #890.
        ClientId::Zcode => 3,
        // opencodereview's llm_response timestamp is now back-calculated to
        // the call start (timestamp - duration_ms) instead of the recorded
        // (end-anchored) timestamp. Follow-up to #890. v2->v3: records without
        // their own `timestamp` now carry a line-number discriminator in the
        // dedup key, so distinct calls sharing a model and token counts no
        // longer collapse into one under the shared file-mtime fallback.
        // Both bumps were precautionary rather than corrective: until the
        // submit path learned to parse opencodereview, the only reader was
        // parse_local_clients, which does not go through this cache, so no
        // entry was ever written under this namespace. 3 is therefore the
        // first version to describe real cache entries — it is not carrying
        // an invalidation debt forward, and a further bump would have had
        // nothing to invalidate.
        ClientId::OpenCodeReview => 3,
        // v3 assigns CLI metering credits per turn instead of putting the
        // conversation sum on the first message. Reparse unchanged sources
        // so cached Unknown costs cannot be token-priced a second time.
        // v4 also reads credits from the structured messages.jsonl turn summary.
        // v5 retains structured turns billed in credits even without text.
        // v6 uses the context window reported by structured turn summaries.
        // v7 refreshes structured turns whose context samples match the request count.
        // v8 invalidates TUI aggregates built before SQLite snapshot context recovery.
        ClientId::Kiro => 8,
        // Kimi v2 checks token buckets without an overflowing sum. v2->v3:
        // symbolic usage-record models now resolve from the latest llm.request.
        // v3->v4: non-positive wire timestamps (kimi-cli `timestamp`,
        // kimi-code `time`) now fall back to the file mtime instead of
        // anchoring the message in a pre-epoch bucket.
        // Workspace indexes are applied after the cache read and do not
        // change the persisted parser output.
        // v4->v5: kimi-code messages now carry `duration_ms` derived from the
        // preceding llm.request timestamp and, when paired, are anchored at that
        // request's start. Untouched wire files keep valid fingerprints, so a
        // warm v4 entry would keep replaying rows with no duration sample and
        // the ms/1K column would stay empty for them.
        // v5->v6: recover native step timing when llm.request is absent.
        // v6->v7: retain legacy request timing across a matching step.begin.
        ClientId::Kimi => 7,
        // v1->v2: cache-write now maps directly from `Input (w/ Cache Write)`
        // instead of subtracting `Input (w/o Cache Write)`, and a numeric CSV
        // `Cost` (including explicit zero) is retained as provider-reported so
        // repricing no longer drops the Team/Enterprise Cursor Token Rate.
        // v2->v3: usage-events JSON keys sessions by `conversationId`, takes cost
        // from the metered `tokenUsage.totalCents` (falling back to
        // `chargedCents`) so plan-included rows keep Cursor's own figure instead
        // of landing unpriced, and uses a UTC-stable synthetic id for the id-less
        // fallback.
        // v3->v4: usage-events rows are collapsed per `usageEventId`, so the
        // repeated snapshots of one event are counted once instead of once per
        // snapshot. The cached rows keep their valid fingerprints — only the
        // parser changed — so without this bump a warm entry would keep
        // replaying the inflated totals.
        // v4->v5: an id-less legacy row that matches an identified event by
        // parsed session, model, and timestamp joins that event's snapshot
        // group instead of being counted beside it. Cached v4 entries of such
        // mixed files would keep serving both copies.
        // v5->v6: the cache keeps every accepted row with its event key, and
        // the Cursor lane performs that same collapse while building a
        // generation-1-versus-2 recount proof. A warm pre-v6 entry already
        // holds only survivors and cannot prove the snapshots generation 2
        // dropped.
        ClientId::Cursor => 6,
        // Initial Reasonix implementation. The fingerprint samples the
        // append-only stats JSONL source so appended records are reparsed.
        // v1->v2: strip a leading BOM and recover records containing
        // undecodable bytes instead of silently dropping the whole record.
        // v2->v3: damaged providers use delimiter-aware family inference.
        // v3->v4 applies that recovery to every family with version-aware
        // boundaries, rejecting family-name substrings inside ordinary words.
        ClientId::Reasonix => 4,
        // v1->v2: per-model token attribution now comes from
        // session_model_usage instead of crediting the whole session to
        // sessions.model, and dedup keys are namespaced per (session, model).
        // v2->v3: a session's buckets are split across the days its logged
        // API calls fall in, so timestamps, per-day rows, and dedup keys all
        // change shape; cached aggregates from before the split must miss.
        // v3->v4: parser-owned key markers distinguish logged evidence from a
        // residual start-day share and from user-controlled date-like suffixes.
        // v4->v5: keep priced and unpriced SQLite usage separate.
        ClientId::Hermes => 5,
        // v1->v2: Unsloth Studio now reads the responding model and provider
        // route from scalar responseDetails fields. Reparse cached rows so
        // local usage stays authoritatively free, metered providers receive
        // estimates, and unknown/custom routes remain explicitly unpriced.
        ClientId::Unsloth => 2,
        // v2 added per-turn usage records. v3 adds the canonical unified log,
        // non-overlapping output/cache/reasoning buckets, and session metadata.
        // v4 scopes unified model attribution by PID generation and exact child
        // session, so the same source can now produce different model IDs.
        // v5 preserves distinct unified events when timestamps and token
        // buckets repeat, and fingerprints the complete sessions metadata tree.
        // v6 persists whether an unknown unified model was deliberately
        // fail-closed due to conflicting child attribution evidence.
        // v6->v7: session files are now parsed past undecodable lines instead
        // of stopping at the first one, and usage dedup keys carry the record's
        // file position. Both change the parse of byte-identical input, so
        // cached entries hold truncated and under-deduplicated output (#1031).
        // v7->v8: turn aggregates retain modelCalls and trustworthy
        // costUsdTicks. Unchanged closed sessions otherwise replay v7 rows with
        // message_count = 1 and no provider-reported cost (#1387).
        // v8->v9: unified inference durations are now measured and anchored
        // at request start, while overlap selection retains the source clock.
        // v9->v10: turn updates cap inclusive cache and reasoning subsets.
        // v10->v11: unified.jsonl metadata lookup now also reads sibling
        // agent-host/sessions/<id>/{meta.json,grok-session-model}, and
        // usage.json tracks sibling updates.jsonl to skip legacy companions.
        // v11->v12: retain each agent-host snapshot's observation clock separately
        // from the rows' event timestamps, including on a warm scan.
        ClientId::Grok => 12,
        // Droid's cumulative session totals now anchor on the settings file's
        // mtime (floored at providerLockTimestamp) instead of the lock
        // timestamp alone, so a long-running session stops reporting every
        // token it ever spent against the day it was started. A session that
        // has since ended never changes its bytes again, so its fingerprint
        // stays valid forever and only this bump discards the v1 anchor.
        // v2->v3: a session's cumulative total is no longer one record at one
        // instant. It is now apportioned across the assistant replies in the
        // sibling transcript, weighted by the context each reply read, so a
        // multi-day session reports against the days it actually ran.
        // v3->v4: a reply is weighted by the context standing before it rather
        // than including its own bytes, so a long answer no longer charges
        // itself for its own output.
        // v4->v5: output and reasoning follow the reply's own size instead of
        // the context it read, a pre-epoch transcript timestamp no longer
        // anchors a share of the session in 1969, and an oversized transcript
        // takes the single-record path. Versions 2 through 4 only ever existed
        // in pre-release builds of this change; the bump past them keeps anyone
        // who ran one from holding a superseded split.
        // v5->v6: a coalesced run of replies now reports how many calls it
        // stands for instead of one, an unreadable file size no longer waives
        // the transcript ceiling, and a transcript that could not be read whole
        // takes the single-record path rather than apportioning the session
        // over the prefix that was read.
        // v6->v7: the apportioned records are attribution fragments of one
        // session, so the session's reply count now rides on exactly one of
        // them. v6 entries carry a count on every record, which `sessionize`
        // reads as one session per record.
        // v7->v8: each call is attributed to the model that served it.
        // `settings.model` is rewritten to whatever is selected at the end of
        // the session, so a switch from Opus to Kimi to DeepSeek used to
        // report the whole cumulative total as DeepSeek. v8 reads
        // `message.modelId` (and, for `auto`, the last routed model), ignores
        // tool-echo assistant rows once a real call is named, and parks each
        // model's request count on its first record. Finished sessions never
        // rewrite their fingerprint, so only this bump rebuilds them.
        // v8->v9: a session past the per-session record cap that switches
        // model often is now folded under the cap. v8 folded only runs of one
        // model, so a session that alternated models on every reply kept one
        // record per reply. v9 folds same-model turns inside windows of the
        // timeline, so cached v8 entries for those sessions are rebuilt.
        // v9->v10: reply counts follow their transcript timestamps rather
        // than the first record per model, fixing date-filtered counts.
        // v10->v11: bounded oversized transcript samples and cumulative
        // deltas preserve dated allocations as an oversized session grows.
        // Keep v10 entries that could still read the whole transcript.
        ClientId::Droid => 11,
        // v1->v2: `compaction/summary` events carry the provider-reported cost
        // of DSH's summarize call and used to fall through unread, so v1
        // entries undercount every session that compacted (#1152). DSH has not
        // shipped in a release, so this only rebuilds caches written by builds
        // from main.
        // v2->v3: idless rows (which is every summary) fell back to a
        // session-scoped dedup key, so a fork without `seedLength` counted the
        // copied summary twice. The key now falls back to `seq`, so v2 entries
        // carry keys that no longer match and must be reparsed.
        // v3->v4: usage now prefers the concrete model reported by the
        // provider (`replayState.response.responseModel`) over the configured
        // request model. Finished DSH transcripts are append-only and keep the
        // same fingerprint, so only this bump replaces cached alias/substitute
        // attribution and its derived pricing.
        // v4->v5: compaction summaries now use their globally stable
        // `data.compactionId` before the per-transcript `seq` fallback. Reparse
        // released v4 rows so unrelated summaries with otherwise identical
        // call data are no longer collapsed across files (#1187).
        // v5->v6: current DSH assistant settlements can keep usage only in
        // their embedded stream, and failed attempts are durable
        // `assistant/attempt` events. Reparse old rows so those provider calls
        // are included in usage and cost totals (#1348).
        // v6->v7: attempt sequence numbers restart in each transcript, so
        // fallback attempt keys now include the session id to avoid merging
        // unrelated sessions in the shared parse lane.
        // v7->v8: a settlement now measures its own call against the
        // `step/start` clock of its `(turn, step)` and carries `duration_ms`.
        // Transcripts are append-only, so every cached row predates that field
        // and would keep the client reporting zero throughput until reparsed.
        // v8->v9: request-header fallback billing evidence is labelled
        // session-level while per-message source evidence remains record-level.
        // v9->v10: stream large transcripts and refuse to cache incomplete
        // reads. Invalidate old cached prefixes from torn compressed frames.
        ClientId::Dsh => 10,
        // First version of the fx (vercel-labs) usage-v2.json parser. Entries
        // are versioned from the start so later parser changes have an
        // obvious local counter to bump, like every other client here.
        // v1->v2: `total_cost` is optional at both the per-model and the
        // snapshot level, and its absence is no longer defaulted to an
        // authoritative $0.00. A snapshot that never carried a cost is
        // byte-identical before and after, so only this bump discards the v1
        // rows still holding a provider-reported zero.
        // v2->v3: preserve prefixed raw model identities for custom pricing.
        // v3->v4: tolerate explicit JSON `null` in fx token counters so cached
        // empty parses from fx 0.0.21+ native v2 logs are reparsed.
        // v4->v5: attribute native usage to its `model_call` records instead of
        // `fx-unknown`, count cached and reasoning tokens once in both formats,
        // and leave usage a fork copied to its source session.
        ClientId::Fx => 5,
        // v1->v2: `amp threads export` payloads carry a per-message
        // `usage.timestamp`. Reparse old rows so those messages move off the
        // synthesized `created + messageId * 1000` time onto their real day.
        ClientId::Amp => 2,
        // These clients parse independent formats. Repeating
        // version numbers across independent parsers is harmless -- every cache
        // identity is namespaced by `client.as_str()` first, so one client's
        // bump can never invalidate or collide with another's entries
        // (`CacheIdentity` / `CachedSourceEntry::matches_identity`). Sharing
        // is reserved for parsers that are the *same code*: those clients
        // are versioned by `SHARED_PARSER_FAMILIES` above, never listed
        // here. No `_ => 1` arm on purpose: adding a client to
        // `define_clients!` fails compilation here until the client is
        // either added to a shared family (its version then derives from
        // the family's driver base) or given an explicit independent arm.
        // v1->v2: headless stats preserve whether they could span several requests.
        ClientId::Gemini => 2,
        // v1->v2: split the cached prefix out of `promptTokenCount`, and the
        // reasoning out of `candidatesTokenCount` when the recorded total
        // shows it inside. Unchanged transcripts must not replay the old
        // double-counted buckets.
        // v2->v3: an explicit `totalTokenCount: 0` (OpenAI-compatible
        // provider without `total_tokens`) keeps the reasoning inside the
        // candidates instead of counting it twice.
        ClientId::Qwen => 3,
        ClientId::Mux => 1,
        ClientId::Crush => 1,
        // v1->v2: date recorded calls by the usage ledger.
        ClientId::Goose => 2,
        // v1->v2: fall back to session_meta / file mtime when usage timestamp is null.
        // v2->v3: resolve Antigravity Gemini 4 orchestrator, worker, and placeholder
        // aliases at parse time so v2 cached rows and derived totals invalidate.
        ClientId::Antigravity => 3,
        // v1->v2: include native ChatGPT subscription threads and use their cumulative totals.
        ClientId::Zed => 2,
        ClientId::Trae => 1,
        ClientId::Warp => 1,
        ClientId::Gjc => 1,
        // Refresh derived reports that counted the cache buckets twice.
        ClientId::CommandCode => 2,
        // v1->v2: reads the 1-hour cache-write bucket into `cache_write_1h`.
        ClientId::Augment => 2,
        // v1->v2: reads the 1-hour cache-write bucket into `cache_write_1h`.
        ClientId::CherryStudio => 2,
        ClientId::Mcode => 2,
        ClientId::LmStudio => 1,
        // v1->v2: split cache-inclusive Hindsight input before pricing. Unchanged
        // monthly ledgers must not replay the old double-counted buckets.
        // v2->v3: distinguish missing cache/input counts from explicit zero.
        // v3->v4: flag impossible cache subsets for cache-inclusive providers.
        ClientId::Hindsight => 4,
        // v2 preserves actual provider identity; v3 clears stale provider
        // metadata when a persisted reset/sentinel snapshot removes it.
        ClientId::Muse => 3,
        // v1->v2: usage comes from the unified session store's recovery
        // journal when `meta.json` has no `stats` block, reconciled with the
        // cumulative `tokenUsage` envelope so calls whose segments already
        // rotated away still count, and every row is attributed to Mistral's
        // hosted billing channel instead of the model name's publisher
        // family.
        // v2->v3: a model the session config assigns to a provider other than
        // `mistral` keeps that provider and no Mistral billing identity.
        // v3->v4: the current generation's folded `tokenUsage` snapshot seeds
        // the journal envelope, so sessions whose retained segments carry no
        // `set_envelope` keep the usage folded before them.
        // v4->v5: unified session rows are dated by `start_time` instead of
        // `end_time`, so a resume can no longer relocate the session's
        // cumulative usage onto the resume day. Warm v4 entries keep the
        // moving `end_time` stamp until their sources change.
        ClientId::Vibe => 5,
        // v1->v2: cumulative total differencing and fork deduplication.
        // v2->v3: dedup keys name the provider session and turn, so a row
        // mirrored from a Claude transcript or Codex rollout can yield to it.
        ClientId::Bb => 3,
        // v1->v2: extract workspace key from project ancestors avoiding
        // subagents and canonicalize BYOK/managed provider metadata.
        ClientId::Qoder => crate::sessions::qoder::QODER_PARSER_BASE_VERSION,
        // v2: dedup keys include canonical interval end/granularity so a
        // carried midnight hour does not suppress its residual daily row.
        ClientId::Capy => 2,
        ClientId::FactoryCloud => 1,
        ClientId::Sable => 1,
        // v2 retains calls with an explicit zero cost and no token counts.
        // v2->v3: delegated sub-agent rows that repeat another record are
        // skipped, and rows written before `schema_version` are counted.
        ClientId::Raven => 3,
        // v2 preserves explicit local zero costs and keys rows by full record and occurrence.
        ClientId::Empryo => 2,
        ClientId::DevinCloud => 1,
        // Shared-family members are versioned by `SHARED_PARSER_FAMILIES`
        // through the roster lookup at the top of this function. Listing
        // them here keeps the match exhaustive at compile time; reaching
        // this arm means a member was dropped from the roster without
        // reclassifying the client, which must fail loudly rather than
        // silently fall back to anything.
        ClientId::Pi
        | ClientId::Kimchi
        | ClientId::Omp
        | ClientId::Senpi
        | ClientId::PrimeAgent
        | ClientId::Proma
        | ClientId::RooCode
        | ClientId::KiloCode
        | ClientId::Cline
        | ClientId::OpenCode
        | ClientId::MiMoCode
        | ClientId::AntigravityCli
        | ClientId::AntigravityExtension
        | ClientId::MiMoDesktop
        | ClientId::Kilo
        | ClientId::CodeBuddy
        | ClientId::WorkBuddy
        | ClientId::Codebuff
        | ClientId::Freebuff => unreachable!(
            "{client:?} is a shared-parser family member missing from SHARED_PARSER_FAMILIES"
        ),
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct CacheKey {
    namespace: String,
    path: CachedPath,
}

impl CacheKey {
    fn new(identity: CacheIdentity, path: &Path) -> Self {
        Self {
            namespace: identity.namespace.to_string(),
            path: CachedPath::from_path(path),
        }
    }

    fn from_entry(entry: &CachedSourceEntry) -> Self {
        Self {
            namespace: entry.parser_namespace.clone(),
            path: entry.path.clone(),
        }
    }

    fn shard_index(&self) -> usize {
        let mut hasher = Sha256::new();
        hasher.update(self.namespace.as_bytes());
        hasher.update([0]);
        self.path.update_digest(&mut hasher);
        let digest = hasher.finalize();
        usize::from(digest[0]) % CACHE_SHARD_COUNT
    }

    fn shard(&self) -> CacheShardKey {
        CacheShardKey {
            namespace: self.namespace.clone(),
            index: self.shard_index(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct CacheShardKey {
    namespace: String,
    index: usize,
}

/// Marks a Claude entry as carrying retention provenance.
///
/// A Claude entry's `fallback_timestamp_indices` lists the messages the live
/// transcript no longer contains. An entry with nothing retained and an entry
/// written before provenance existed both leave that vector empty, so the
/// vector alone cannot answer "is this legacy?" — and answering it wrong
/// either strands stale rows (see
/// [`CachedSourceEntry::needs_retention_provenance_migration`]) or re-parses
/// every Claude transcript on every scan forever.
///
/// The marker also versions retention-preserving parser rebuilds. Generation 2
/// reads advisor iterations that generation 1 ignored. The old marker forces
/// one live reparse through the retaining loader, preserving compacted turns
/// rather than evicting the whole source cache with a parser-version bump.
/// Generation 3 synchronizes advisor billing identities with their final parent.
/// No generation marker is a real message index; the serialized layout is unchanged.
// Generation 4 preserves record-over-session billing evidence when streamed
// tool-result duplicates arrive in either order.
const CLAUDE_RETAINED_PARSE_GENERATION: u32 = 4;
const CLAUDE_RETENTION_PROVENANCE_MARKER: usize =
    usize::MAX - (CLAUDE_RETAINED_PARSE_GENERATION as usize - 1);

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct CachedSourceEntry {
    parser_namespace: String,
    parser_version: u32,
    pub path: CachedPath,
    pub fingerprint: SourceFingerprint,
    /// Not always a pure function of the source file. For a namespace that
    /// `retained_history_key_filter` covers, this can hold messages the live
    /// file no longer contains, and re-parsing will not reproduce them — the
    /// cache is the only copy. That is what makes a parser_version bump for
    /// those namespaces lossy rather than merely cold.
    pub messages: Vec<UnifiedMessage>,
    /// Namespace-specific indices that have to survive with the message vector.
    ///
    /// For Codex these identify fallback-timestamp messages. For Claude they
    /// identify messages retained after the live transcript stopped containing
    /// them, plus a trailing [`CLAUDE_RETENTION_PROVENANCE_MARKER`]. Claude
    /// never used this vector before retention provenance, so the second
    /// interpretation preserves the existing bincode layout and avoids a
    /// cache-format bump that would discard unrecoverable compacted history.
    pub fallback_timestamp_indices: Vec<usize>,
    pub codex_incremental: Option<CodexIncrementalCache>,
    /// Prime-only metadata used to reconcile fork aggregates with child
    /// transcripts. It shares this entry's parser identity and fingerprint, so
    /// a message cache hit can never pair with accounting from different bytes.
    pub prime_accounting: Option<crate::sessions::prime_agent::PrimeFileAccounting>,
    /// OpenCode-only mark saying how far a previous scan of this database got,
    /// so the next one reads only the rows that changed. Like the fields above
    /// it lives on the entry rather than beside it: a mark paired with anything
    /// other than the message list it was taken with would skip rows and
    /// under-report.
    pub opencode_incremental: Option<crate::sessions::opencode_schema::OpenCodeIncrementalState>,
    /// MiMo-only parallel row provenance. This is NOT another v7 positional
    /// field: the namespace-specific envelope serializes it beside that entry.
    #[serde(skip)]
    pub micode_metadata: Option<Vec<crate::sessions::micode::MiMoRowMetadata>>,
    pub billing_identity_generation: u32,
    /// Claude-only point a later scan of a grown transcript continues from.
    /// Like MiMo's provenance it is serialized beside the entry in a Claude
    /// envelope, so the positional layout of Claude entries, which hold
    /// retained history, does not change.
    #[serde(skip)]
    pub claude_checkpoint: Option<crate::sessions::claudecode::ClaudeCheckpoint>,
    /// Serialized separately in the Droid namespace envelope.
    #[serde(skip)]
    pub droid_checkpoint: Option<crate::sessions::droid::DroidCheckpoint>,
}

/// TokenBreakdown wire layout used by cache formats 4 through 8, before
/// `cache_write_1h` was added. Every legacy message type below embeds this
/// rather than the live `TokenBreakdown`, so a future field on the live type
/// cannot silently misalign these frozen payloads again.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct LegacyTokenBreakdownV8 {
    input: i64,
    output: i64,
    cache_read: i64,
    cache_write: i64,
    reasoning: i64,
}

impl From<LegacyTokenBreakdownV8> for crate::TokenBreakdown {
    fn from(tokens: LegacyTokenBreakdownV8) -> Self {
        Self {
            input: tokens.input,
            output: tokens.output,
            cache_read: tokens.cache_read,
            cache_write: tokens.cache_write,
            cache_write_1h: 0,
            reasoning: tokens.reasoning,
        }
    }
}

impl From<crate::TokenBreakdown> for LegacyTokenBreakdownV8 {
    fn from(tokens: crate::TokenBreakdown) -> Self {
        Self {
            input: tokens.input,
            output: tokens.output,
            cache_read: tokens.cache_read,
            cache_write: tokens.cache_write,
            reasoning: tokens.reasoning,
        }
    }
}

/// TokenBreakdown wire layout used by cache format 9, before
/// `parent_session_id` was added. The live `TokenBreakdown` is frozen here so
/// a future field on it cannot silently misalign version-9 shards the way the
/// live type once did for the versions above.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct LegacyTokenBreakdownV9 {
    input: i64,
    output: i64,
    cache_read: i64,
    cache_write: i64,
    cache_write_1h: i64,
    reasoning: i64,
}

impl From<LegacyTokenBreakdownV9> for crate::TokenBreakdown {
    fn from(tokens: LegacyTokenBreakdownV9) -> Self {
        Self {
            input: tokens.input,
            output: tokens.output,
            cache_read: tokens.cache_read,
            cache_write: tokens.cache_write,
            cache_write_1h: tokens.cache_write_1h,
            reasoning: tokens.reasoning,
        }
    }
}

impl From<crate::TokenBreakdown> for LegacyTokenBreakdownV9 {
    fn from(tokens: crate::TokenBreakdown) -> Self {
        Self {
            input: tokens.input,
            output: tokens.output,
            cache_read: tokens.cache_read,
            cache_write: tokens.cache_write,
            cache_write_1h: tokens.cache_write_1h,
            reasoning: tokens.reasoning,
        }
    }
}

/// UnifiedMessage wire layout used by cache formats 4 through 7, before
/// `service_tier` was added. Bincode encodes struct fields positionally, so
/// decoding these payloads directly as the current UnifiedMessage would shift
/// every field after `cost_source` and can corrupt retained cache data.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct LegacyUnifiedMessageV7 {
    client: String,
    model_id: String,
    provider_id: String,
    session_id: String,
    workspace_key: Option<String>,
    workspace_label: Option<String>,
    timestamp: i64,
    date: String,
    tokens: LegacyTokenBreakdownV8,
    cost: f64,
    cost_source: crate::sessions::CostSource,
    duration_ms: Option<i64>,
    message_count: i32,
    agent: Option<String>,
    dedup_key: Option<String>,
    session_title: Option<String>,
    is_turn_start: bool,
    model_attribution_conflicted: bool,
}

impl From<LegacyUnifiedMessageV7> for UnifiedMessage {
    fn from(message: LegacyUnifiedMessageV7) -> Self {
        Self {
            client: message.client.into(),
            model_id: message.model_id.into(),
            provider_id: message.provider_id.into(),
            session_id: message.session_id.into(),
            workspace_key: message.workspace_key.map(crate::sessions::SharedStr::from),
            workspace_label: message
                .workspace_label
                .map(crate::sessions::SharedStr::from),
            timestamp: message.timestamp,
            date: message.date.into(),
            tokens: message.tokens.into(),
            cost: message.cost,
            cost_source: message.cost_source,
            service_tier: None,
            duration_ms: message.duration_ms,
            message_count: message.message_count,
            agent: message.agent.map(crate::sessions::SharedStr::from),
            dedup_key: message.dedup_key,
            session_title: message.session_title.map(crate::sessions::SharedStr::from),
            parent_session_id: None,
            copilot_context: None,
            copilot_request: None,
            claude_entry_uuid: Default::default(),
            codex_response_id: None,
            grok_snapshot_updated_at: None,
            gemini_stats_aggregate: false,
            cache_hit_rate_incomplete: false,
            machine_label: None,
            is_turn_start: message.is_turn_start,
            model_attribution_conflicted: message.model_attribution_conflicted,
            billing_identity: crate::sessions::BillingIdentity::Unknown,
            pricing_model_id: None,
            estimate_status: crate::sessions::EstimateStatus::Unpriced,
        }
    }
}

/// Rewrites a current message into the version-7 layout, so the migration
/// tests can write the shards a previous release left behind.
#[cfg(test)]
impl From<UnifiedMessage> for LegacyUnifiedMessageV7 {
    fn from(message: UnifiedMessage) -> Self {
        Self {
            client: message.client.to_string(),
            model_id: message.model_id.to_string(),
            provider_id: message.provider_id.to_string(),
            session_id: message.session_id.to_string(),
            workspace_key: message.workspace_key.map(String::from),
            workspace_label: message.workspace_label.map(String::from),
            timestamp: message.timestamp,
            date: message.date.to_string(),
            tokens: message.tokens.into(),
            cost: message.cost,
            cost_source: message.cost_source,
            duration_ms: message.duration_ms,
            message_count: message.message_count,
            agent: message.agent.map(String::from),
            dedup_key: message.dedup_key,
            session_title: message.session_title.map(String::from),
            is_turn_start: message.is_turn_start,
            model_attribution_conflicted: message.model_attribution_conflicted,
        }
    }
}

fn migrate_legacy_messages(messages: Vec<LegacyUnifiedMessageV7>) -> Vec<UnifiedMessage> {
    messages.into_iter().map(UnifiedMessage::from).collect()
}

/// UnifiedMessage wire layout used by cache format 8, before `cache_write_1h`
/// was added. Structurally identical to the live `UnifiedMessage` (version 8
/// already carried `service_tier`) except for the frozen token breakdown.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct LegacyUnifiedMessageV8 {
    client: String,
    model_id: String,
    provider_id: String,
    session_id: String,
    workspace_key: Option<String>,
    workspace_label: Option<String>,
    timestamp: i64,
    date: String,
    tokens: LegacyTokenBreakdownV8,
    cost: f64,
    cost_source: crate::sessions::CostSource,
    service_tier: Option<String>,
    duration_ms: Option<i64>,
    message_count: i32,
    agent: Option<String>,
    dedup_key: Option<String>,
    session_title: Option<String>,
    is_turn_start: bool,
    model_attribution_conflicted: bool,
}

impl From<LegacyUnifiedMessageV8> for UnifiedMessage {
    fn from(message: LegacyUnifiedMessageV8) -> Self {
        Self {
            client: message.client.into(),
            model_id: message.model_id.into(),
            provider_id: message.provider_id.into(),
            session_id: message.session_id.into(),
            workspace_key: message.workspace_key.map(crate::sessions::SharedStr::from),
            workspace_label: message
                .workspace_label
                .map(crate::sessions::SharedStr::from),
            timestamp: message.timestamp,
            date: message.date.into(),
            tokens: message.tokens.into(),
            cost: message.cost,
            cost_source: message.cost_source,
            service_tier: message.service_tier.map(crate::sessions::SharedStr::from),
            duration_ms: message.duration_ms,
            message_count: message.message_count,
            agent: message.agent.map(crate::sessions::SharedStr::from),
            dedup_key: message.dedup_key,
            session_title: message.session_title.map(crate::sessions::SharedStr::from),
            parent_session_id: None,
            copilot_context: None,
            copilot_request: None,
            claude_entry_uuid: Default::default(),
            codex_response_id: None,
            grok_snapshot_updated_at: None,
            gemini_stats_aggregate: false,
            cache_hit_rate_incomplete: false,
            machine_label: None,
            is_turn_start: message.is_turn_start,
            model_attribution_conflicted: message.model_attribution_conflicted,
            billing_identity: crate::sessions::BillingIdentity::Unknown,
            pricing_model_id: None,
            estimate_status: crate::sessions::EstimateStatus::Unpriced,
        }
    }
}

impl From<UnifiedMessage> for LegacyUnifiedMessageV8 {
    fn from(message: UnifiedMessage) -> Self {
        Self {
            client: message.client.to_string(),
            model_id: message.model_id.to_string(),
            provider_id: message.provider_id.to_string(),
            session_id: message.session_id.to_string(),
            workspace_key: message.workspace_key.map(String::from),
            workspace_label: message.workspace_label.map(String::from),
            timestamp: message.timestamp,
            date: message.date.to_string(),
            tokens: message.tokens.into(),
            cost: message.cost,
            cost_source: message.cost_source,
            service_tier: message.service_tier.map(String::from),
            duration_ms: message.duration_ms,
            message_count: message.message_count,
            agent: message.agent.map(String::from),
            dedup_key: message.dedup_key,
            session_title: message.session_title.map(String::from),
            is_turn_start: message.is_turn_start,
            model_attribution_conflicted: message.model_attribution_conflicted,
        }
    }
}

fn migrate_legacy_v8_messages(messages: Vec<LegacyUnifiedMessageV8>) -> Vec<UnifiedMessage> {
    messages.into_iter().map(UnifiedMessage::from).collect()
}

/// UnifiedMessage wire layout used by cache format 9, before
/// `parent_session_id` was added. Everything else matches the live type,
/// including `service_tier` and the 1-hour cache-write bucket.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct LegacyUnifiedMessageV9 {
    client: String,
    model_id: String,
    provider_id: String,
    session_id: String,
    workspace_key: Option<String>,
    workspace_label: Option<String>,
    timestamp: i64,
    date: String,
    tokens: LegacyTokenBreakdownV9,
    cost: f64,
    cost_source: crate::sessions::CostSource,
    service_tier: Option<String>,
    duration_ms: Option<i64>,
    message_count: i32,
    agent: Option<String>,
    dedup_key: Option<String>,
    session_title: Option<String>,
    is_turn_start: bool,
    model_attribution_conflicted: bool,
}

impl From<LegacyUnifiedMessageV9> for UnifiedMessage {
    fn from(message: LegacyUnifiedMessageV9) -> Self {
        Self {
            client: message.client.into(),
            model_id: message.model_id.into(),
            provider_id: message.provider_id.into(),
            session_id: message.session_id.into(),
            workspace_key: message.workspace_key.map(crate::sessions::SharedStr::from),
            workspace_label: message
                .workspace_label
                .map(crate::sessions::SharedStr::from),
            timestamp: message.timestamp,
            date: message.date.into(),
            tokens: message.tokens.into(),
            cost: message.cost,
            cost_source: message.cost_source,
            service_tier: message.service_tier.map(crate::sessions::SharedStr::from),
            duration_ms: message.duration_ms,
            message_count: message.message_count,
            agent: message.agent.map(crate::sessions::SharedStr::from),
            dedup_key: message.dedup_key,
            session_title: message.session_title.map(crate::sessions::SharedStr::from),
            parent_session_id: None,
            copilot_context: None,
            copilot_request: None,
            claude_entry_uuid: Default::default(),
            codex_response_id: None,
            grok_snapshot_updated_at: None,
            gemini_stats_aggregate: false,
            cache_hit_rate_incomplete: false,
            machine_label: None,
            is_turn_start: message.is_turn_start,
            model_attribution_conflicted: message.model_attribution_conflicted,
            billing_identity: crate::sessions::BillingIdentity::Unknown,
            pricing_model_id: None,
            estimate_status: crate::sessions::EstimateStatus::Unpriced,
        }
    }
}

/// Rewrites a current message into the version-9 layout, so the migration
/// tests can write the shards the previous release left behind.
#[cfg(test)]
impl From<UnifiedMessage> for LegacyUnifiedMessageV9 {
    fn from(message: UnifiedMessage) -> Self {
        Self {
            client: message.client.to_string(),
            model_id: message.model_id.to_string(),
            provider_id: message.provider_id.to_string(),
            session_id: message.session_id.to_string(),
            workspace_key: message.workspace_key.map(String::from),
            workspace_label: message.workspace_label.map(String::from),
            timestamp: message.timestamp,
            date: message.date.to_string(),
            tokens: message.tokens.into(),
            cost: message.cost,
            cost_source: message.cost_source,
            service_tier: message.service_tier.map(String::from),
            duration_ms: message.duration_ms,
            message_count: message.message_count,
            agent: message.agent.map(String::from),
            dedup_key: message.dedup_key,
            session_title: message.session_title.map(String::from),
            is_turn_start: message.is_turn_start,
            model_attribution_conflicted: message.model_attribution_conflicted,
        }
    }
}

fn migrate_legacy_v9_messages(messages: Vec<LegacyUnifiedMessageV9>) -> Vec<UnifiedMessage> {
    messages.into_iter().map(UnifiedMessage::from).collect()
}

/// Exact version-7 entry layout, before UnifiedMessage gained service_tier.
/// The serde-skipped MiMo metadata was stored beside entries in its own v8
/// envelope and is therefore absent here.
#[derive(Debug, Serialize, Deserialize)]
struct LegacyCachedSourceEntryV7 {
    parser_namespace: String,
    parser_version: u32,
    path: CachedPath,
    fingerprint: SourceFingerprint,
    messages: Vec<LegacyUnifiedMessageV7>,
    fallback_timestamp_indices: Vec<usize>,
    codex_incremental: Option<LegacyCodexIncrementalV14>,
    prime_accounting: Option<crate::sessions::prime_agent::PrimeFileAccounting>,
    opencode_incremental: Option<crate::sessions::opencode_schema::OpenCodeIncrementalState>,
}

impl From<LegacyCachedSourceEntryV7> for CachedSourceEntry {
    fn from(entry: LegacyCachedSourceEntryV7) -> Self {
        Self {
            parser_namespace: entry.parser_namespace,
            parser_version: entry.parser_version,
            path: entry.path,
            fingerprint: entry.fingerprint,
            messages: migrate_legacy_messages(entry.messages),
            fallback_timestamp_indices: entry.fallback_timestamp_indices,
            codex_incremental: entry.codex_incremental.map(Into::into),
            prime_accounting: entry.prime_accounting,
            opencode_incremental: entry.opencode_incremental,
            micode_metadata: None,
            claude_checkpoint: None,
            droid_checkpoint: None,
            billing_identity_generation: 0,
        }
    }
}

/// Exact version-8 entry layout, before `TokenBreakdown` gained
/// `cache_write_1h`. Same shape as version 7 otherwise, since `service_tier`
/// (the version-7-to-8 change) lives on the message, not the entry.
#[derive(Debug, Serialize, Deserialize)]
struct LegacyCachedSourceEntryV8 {
    parser_namespace: String,
    parser_version: u32,
    path: CachedPath,
    fingerprint: SourceFingerprint,
    messages: Vec<LegacyUnifiedMessageV8>,
    fallback_timestamp_indices: Vec<usize>,
    codex_incremental: Option<LegacyCodexIncrementalV14>,
    prime_accounting: Option<crate::sessions::prime_agent::PrimeFileAccounting>,
    opencode_incremental: Option<crate::sessions::opencode_schema::OpenCodeIncrementalState>,
}

impl From<LegacyCachedSourceEntryV8> for CachedSourceEntry {
    fn from(entry: LegacyCachedSourceEntryV8) -> Self {
        Self {
            parser_namespace: entry.parser_namespace,
            parser_version: entry.parser_version,
            path: entry.path,
            fingerprint: entry.fingerprint,
            messages: migrate_legacy_v8_messages(entry.messages),
            fallback_timestamp_indices: entry.fallback_timestamp_indices,
            codex_incremental: entry.codex_incremental.map(Into::into),
            prime_accounting: entry.prime_accounting,
            opencode_incremental: entry.opencode_incremental,
            micode_metadata: None,
            claude_checkpoint: None,
            droid_checkpoint: None,
            billing_identity_generation: 0,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct LegacyUnifiedMessageV10 {
    client: String,
    model_id: String,
    provider_id: String,
    session_id: String,
    workspace_key: Option<String>,
    workspace_label: Option<String>,
    timestamp: i64,
    date: String,
    tokens: crate::TokenBreakdown,
    cost: f64,
    cost_source: crate::sessions::CostSource,
    service_tier: Option<String>,
    duration_ms: Option<i64>,
    message_count: i32,
    agent: Option<String>,
    dedup_key: Option<String>,
    session_title: Option<String>,
    parent_session_id: Option<String>,
    is_turn_start: bool,
    model_attribution_conflicted: bool,
}

impl From<LegacyUnifiedMessageV10> for UnifiedMessage {
    fn from(message: LegacyUnifiedMessageV10) -> Self {
        Self {
            client: message.client.into(),
            model_id: message.model_id.into(),
            provider_id: message.provider_id.into(),
            session_id: message.session_id.into(),
            workspace_key: message.workspace_key.map(crate::sessions::SharedStr::from),
            workspace_label: message
                .workspace_label
                .map(crate::sessions::SharedStr::from),
            timestamp: message.timestamp,
            date: message.date.into(),
            tokens: message.tokens,
            cost: message.cost,
            cost_source: message.cost_source,
            service_tier: message.service_tier.map(crate::sessions::SharedStr::from),
            duration_ms: message.duration_ms,
            message_count: message.message_count,
            agent: message.agent.map(crate::sessions::SharedStr::from),
            dedup_key: message.dedup_key,
            session_title: message.session_title.map(crate::sessions::SharedStr::from),
            parent_session_id: message
                .parent_session_id
                .map(crate::sessions::SharedStr::from),
            is_turn_start: message.is_turn_start,
            model_attribution_conflicted: message.model_attribution_conflicted,
            copilot_context: None,
            copilot_request: None,
            claude_entry_uuid: Default::default(),
            codex_response_id: None,
            grok_snapshot_updated_at: None,
            gemini_stats_aggregate: false,
            cache_hit_rate_incomplete: false,
            machine_label: None,
            billing_identity: crate::sessions::BillingIdentity::Unknown,
            pricing_model_id: None,
            estimate_status: crate::sessions::EstimateStatus::Unpriced,
        }
    }
}
#[cfg(test)]
impl From<UnifiedMessage> for LegacyUnifiedMessageV10 {
    fn from(message: UnifiedMessage) -> Self {
        Self {
            client: message.client.to_string(),
            model_id: message.model_id.to_string(),
            provider_id: message.provider_id.to_string(),
            session_id: message.session_id.to_string(),
            workspace_key: message.workspace_key.map(String::from),
            workspace_label: message.workspace_label.map(String::from),
            timestamp: message.timestamp,
            date: message.date.to_string(),
            tokens: message.tokens,
            cost: message.cost,
            cost_source: message.cost_source,
            service_tier: message.service_tier.map(String::from),
            duration_ms: message.duration_ms,
            message_count: message.message_count,
            agent: message.agent.map(String::from),
            dedup_key: message.dedup_key,
            session_title: message.session_title.map(String::from),
            parent_session_id: message.parent_session_id.map(String::from),
            is_turn_start: message.is_turn_start,
            model_attribution_conflicted: message.model_attribution_conflicted,
        }
    }
}

/// Released version-10 entry layout, including parent linkage and the 1-hour
/// cache-write bucket, before billing identity was added. The Codex state is
/// positional too, so its wire type is selected by the envelope's parser version
/// only after the parser-identity guard has accepted the shard.
#[derive(Debug, Serialize, Deserialize)]
struct LegacyCachedSourceEntryV10<C = LegacyCodexIncrementalV15> {
    parser_namespace: String,
    parser_version: u32,
    path: CachedPath,
    fingerprint: SourceFingerprint,
    messages: Vec<LegacyUnifiedMessageV10>,
    fallback_timestamp_indices: Vec<usize>,
    codex_incremental: Option<C>,
    prime_accounting: Option<crate::sessions::prime_agent::PrimeFileAccounting>,
    opencode_incremental: Option<crate::sessions::opencode_schema::OpenCodeIncrementalState>,
}

impl<C: Into<CodexIncrementalCache>> From<LegacyCachedSourceEntryV10<C>> for CachedSourceEntry {
    fn from(entry: LegacyCachedSourceEntryV10<C>) -> Self {
        Self {
            parser_namespace: entry.parser_namespace,
            parser_version: entry.parser_version,
            path: entry.path,
            fingerprint: entry.fingerprint,
            messages: entry.messages.into_iter().map(Into::into).collect(),
            fallback_timestamp_indices: entry.fallback_timestamp_indices,
            codex_incremental: entry.codex_incremental.map(Into::into),
            prime_accounting: entry.prime_accounting,
            opencode_incremental: entry.opencode_incremental,
            micode_metadata: None,
            claude_checkpoint: None,
            droid_checkpoint: None,
            billing_identity_generation: 0,
        }
    }
}

// Main 68a4324's Claude-v12 checkpoint layout. All values are deliberately
// discarded after decoding; never substitute the live checkpoint type here.
#[derive(Debug, Deserialize)]
struct LegacyClaudeCheckpointV12 {
    _client_id: String,
    _metadata_provider_hint: Option<String>,
    _consumed_offset: u64,
    _prefix_sha256: [u8; 32],
    _message_count: usize,
    _message_digest: [u8; 32],
    _integrity_digest: [u8; 32],
    _unclamped_cache_write_1h: Vec<(usize, i64)>,
    _state: LegacyClaudeParseStateV12,
}

#[derive(Debug, Deserialize)]
struct LegacyClaudeParseStateV12 {
    _session_id: String,
    _provider_confidences: Vec<u8>,
    _split_reporting_dedup_keys: HashSet<String>,
    _pending_turn_start: bool,
    _pending_request_start_timestamp_ms: Option<i64>,
    _last_model: Option<String>,
    _last_provider_hint: Option<String>,
    _suppress_unattributed_tool_results: bool,
    _sidechain_agent: Option<String>,
    _sidechain_detected: bool,
}

/// Exact version-9 entry layout, before `UnifiedMessage` gained
/// `parent_session_id`. Same shape as version 8 otherwise, and it already
/// carries the 1-hour cache-write bucket.
#[derive(Debug, Serialize, Deserialize)]
struct LegacyCachedSourceEntryV9 {
    parser_namespace: String,
    parser_version: u32,
    path: CachedPath,
    fingerprint: SourceFingerprint,
    messages: Vec<LegacyUnifiedMessageV9>,
    fallback_timestamp_indices: Vec<usize>,
    codex_incremental: Option<LegacyCodexIncrementalV14>,
    prime_accounting: Option<crate::sessions::prime_agent::PrimeFileAccounting>,
    opencode_incremental: Option<crate::sessions::opencode_schema::OpenCodeIncrementalState>,
}

impl From<LegacyCachedSourceEntryV9> for CachedSourceEntry {
    fn from(entry: LegacyCachedSourceEntryV9) -> Self {
        Self {
            parser_namespace: entry.parser_namespace,
            parser_version: entry.parser_version,
            path: entry.path,
            fingerprint: entry.fingerprint,
            messages: migrate_legacy_v9_messages(entry.messages),
            fallback_timestamp_indices: entry.fallback_timestamp_indices,
            codex_incremental: entry.codex_incremental.map(Into::into),
            prime_accounting: entry.prime_accounting,
            opencode_incremental: entry.opencode_incremental,
            micode_metadata: None,
            claude_checkpoint: None,
            droid_checkpoint: None,
            billing_identity_generation: 0,
        }
    }
}

/// Exact version-4 entry layout. Keeping this wire type lets existing shards
/// migrate without discarding cached messages for unrelated clients. Prime
/// entries convert with no accounting and are backfilled once on their next
/// unchanged scan.
#[derive(Debug, Serialize, Deserialize)]
struct LegacyCachedSourceEntryV4 {
    parser_namespace: String,
    parser_version: u32,
    path: CachedPath,
    fingerprint: SourceFingerprint,
    messages: Vec<LegacyUnifiedMessageV7>,
    fallback_timestamp_indices: Vec<usize>,
    codex_incremental: Option<LegacyCodexIncrementalV14>,
}

impl From<LegacyCachedSourceEntryV4> for CachedSourceEntry {
    fn from(entry: LegacyCachedSourceEntryV4) -> Self {
        Self {
            parser_namespace: entry.parser_namespace,
            parser_version: entry.parser_version,
            path: entry.path,
            fingerprint: entry.fingerprint,
            messages: migrate_legacy_messages(entry.messages),
            fallback_timestamp_indices: entry.fallback_timestamp_indices,
            codex_incremental: entry.codex_incremental.map(Into::into),
            prime_accounting: None,
            opencode_incremental: None,
            micode_metadata: None,
            claude_checkpoint: None,
            droid_checkpoint: None,
            billing_identity_generation: 0,
        }
    }
}

/// Exact version-5 entry layout, migrated for the same reason version 4 is.
/// An OpenCode entry arrives with no incremental mark and takes one full parse
/// to acquire it, which is what it would have done anyway.
#[derive(Debug, Serialize, Deserialize)]
struct LegacyCachedSourceEntryV5 {
    parser_namespace: String,
    parser_version: u32,
    path: CachedPath,
    fingerprint: SourceFingerprint,
    messages: Vec<LegacyUnifiedMessageV7>,
    fallback_timestamp_indices: Vec<usize>,
    codex_incremental: Option<LegacyCodexIncrementalV14>,
    prime_accounting: Option<crate::sessions::prime_agent::PrimeFileAccounting>,
}

impl From<LegacyCachedSourceEntryV5> for CachedSourceEntry {
    fn from(entry: LegacyCachedSourceEntryV5) -> Self {
        Self {
            parser_namespace: entry.parser_namespace,
            parser_version: entry.parser_version,
            path: entry.path,
            fingerprint: entry.fingerprint,
            messages: migrate_legacy_messages(entry.messages),
            fallback_timestamp_indices: entry.fallback_timestamp_indices,
            codex_incremental: entry.codex_incremental.map(Into::into),
            prime_accounting: entry.prime_accounting,
            opencode_incremental: None,
            micode_metadata: None,
            claude_checkpoint: None,
            droid_checkpoint: None,
            billing_identity_generation: 0,
        }
    }
}

/// Exact version-6 OpenCode mark layout. The aggregate/probe-based state has
/// no trustworthy row provenance to synthesize during migration, so OpenCode
/// entries keep their parsed messages but drop only this mark and rebuild it
/// on the next changed-database scan.
#[derive(Debug, Serialize, Deserialize)]
struct LegacyOpenCodeGroupMarkV6 {
    query_digest: u64,
    row_count: i64,
    created_high_water: i64,
    updated_high_water: i64,
    metadata_high_water: i64,
}

#[derive(Debug, Serialize, Deserialize)]
struct LegacyOpenCodeIncrementalStateV6 {
    groups: Vec<Option<LegacyOpenCodeGroupMarkV6>>,
    merged_dedup_keys: Vec<String>,
}

#[derive(Debug, Serialize, Deserialize)]
struct LegacyCachedSourceEntryV6 {
    parser_namespace: String,
    parser_version: u32,
    path: CachedPath,
    fingerprint: SourceFingerprint,
    messages: Vec<LegacyUnifiedMessageV7>,
    fallback_timestamp_indices: Vec<usize>,
    codex_incremental: Option<LegacyCodexIncrementalV14>,
    prime_accounting: Option<crate::sessions::prime_agent::PrimeFileAccounting>,
    opencode_incremental: Option<LegacyOpenCodeIncrementalStateV6>,
}

impl From<LegacyCachedSourceEntryV6> for CachedSourceEntry {
    fn from(entry: LegacyCachedSourceEntryV6) -> Self {
        Self {
            parser_namespace: entry.parser_namespace,
            parser_version: entry.parser_version,
            path: entry.path,
            fingerprint: entry.fingerprint,
            messages: migrate_legacy_messages(entry.messages),
            fallback_timestamp_indices: entry.fallback_timestamp_indices,
            codex_incremental: entry.codex_incremental.map(Into::into),
            prime_accounting: entry.prime_accounting,
            opencode_incremental: None,
            micode_metadata: None,
            claude_checkpoint: None,
            droid_checkpoint: None,
            billing_identity_generation: 0,
        }
    }
}

impl CachedSourceEntry {
    pub(crate) fn new(
        identity: CacheIdentity,
        path: &Path,
        fingerprint: SourceFingerprint,
        messages: Vec<UnifiedMessage>,
        fallback_timestamp_indices: Vec<usize>,
        codex_incremental: Option<CodexIncrementalCache>,
    ) -> Self {
        Self {
            parser_namespace: identity.namespace.to_string(),
            parser_version: identity.parser_version,
            path: CachedPath::from_path(path),
            fingerprint,
            messages,
            fallback_timestamp_indices,
            codex_incremental,
            prime_accounting: None,
            opencode_incremental: None,
            micode_metadata: None,
            claude_checkpoint: None,
            droid_checkpoint: None,
            billing_identity_generation: 1,
        }
    }

    pub(crate) fn with_micode_metadata(
        mut self,
        metadata: Vec<crate::sessions::micode::MiMoRowMetadata>,
    ) -> Self {
        self.micode_metadata = Some(metadata);
        self
    }

    /// Attach the point a later Claude scan resumes from. It describes the
    /// first `message_count` messages of this entry, which are the live parse;
    /// retained history follows them.
    pub(crate) fn with_claude_checkpoint(
        mut self,
        checkpoint: Option<crate::sessions::claudecode::ClaudeCheckpoint>,
    ) -> Self {
        self.claude_checkpoint = checkpoint;
        self
    }

    pub(crate) fn has_valid_micode_metadata(&self) -> bool {
        self.micode_metadata.as_ref().is_some_and(|metadata| {
            metadata.len() == self.messages.len() && metadata.iter().all(|row| row.is_valid())
        })
    }

    pub(crate) fn with_droid_checkpoint(
        mut self,
        checkpoint: crate::sessions::droid::DroidCheckpoint,
    ) -> Self {
        self.droid_checkpoint = Some(checkpoint);
        self
    }

    /// Attach the mark a later OpenCode scan resumes from.
    pub(crate) fn with_opencode_incremental(
        mut self,
        incremental: Option<crate::sessions::opencode_schema::OpenCodeIncrementalState>,
    ) -> Self {
        self.opencode_incremental = incremental;
        self
    }

    pub(crate) fn with_prime_accounting(
        mut self,
        accounting: crate::sessions::prime_agent::PrimeFileAccounting,
    ) -> Self {
        self.prime_accounting = Some(accounting);
        self
    }

    fn identity_is_current(&self) -> bool {
        CacheIdentity::current_for_namespace(&self.parser_namespace)
            .is_some_and(|identity| identity.parser_version == self.parser_version)
    }

    fn matches_identity(&self, identity: CacheIdentity) -> bool {
        self.parser_namespace == identity.namespace
            && self.parser_version == identity.parser_version
    }

    /// Moves everything that scales with the transcript out of this entry,
    /// leaving the metadata a later `remove` or shard rewrite still needs.
    ///
    /// The husk left behind reports no messages, which every warm-hit check
    /// already treats as "not usable" — so a second lookup degrades to a
    /// re-parse rather than serving a truncated entry. See
    /// [`SourceMessageCache::take`] for why that second lookup cannot happen
    /// for the namespaces where a re-parse would lose history.
    fn take_payload(&mut self) -> Self {
        Self {
            parser_namespace: self.parser_namespace.clone(),
            parser_version: self.parser_version,
            path: self.path.clone(),
            fingerprint: self.fingerprint.clone(),
            messages: std::mem::take(&mut self.messages),
            fallback_timestamp_indices: std::mem::take(&mut self.fallback_timestamp_indices),
            codex_incremental: self.codex_incremental.take(),
            prime_accounting: self.prime_accounting.take(),
            opencode_incremental: self.opencode_incremental.take(),
            billing_identity_generation: self.billing_identity_generation,
            micode_metadata: self.micode_metadata.take(),
            claude_checkpoint: self.claude_checkpoint.take(),
            droid_checkpoint: self.droid_checkpoint.take(),
        }
    }

    pub(crate) fn is_claude_namespace(&self) -> bool {
        self.parser_namespace == ClientId::Claude.as_str()
    }

    /// Whether this Claude entry needs a retention-preserving parser rebuild.
    ///
    /// Entries written before the provenance marker existed carry retained
    /// turns mixed in with live ones and no way to tell them apart, so reading
    /// one as-is presents a stale copy of a response as if the live transcript
    /// still contained it. The reader rebuilds those entries once (see
    /// `lib.rs`), which re-derives the retained set from the live bytes and
    /// writes the current marker, and this then reports `false` until another
    /// retention-preserving parser generation is introduced.
    ///
    /// The distinction has to survive on disk, and it cannot be a new struct
    /// field: `CachedSourceEntry` is bincode-encoded without field names, so
    /// adding one needs a `CACHE_FORMAT_VERSION` bump, and that discards every
    /// Claude entry — including the compacted assistant turns only the cache
    /// still holds. The marker rides inside the existing index vector instead.
    pub(crate) fn needs_retention_provenance_migration(&self) -> bool {
        self.is_claude_namespace()
            && !self
                .fallback_timestamp_indices
                .contains(&CLAUDE_RETENTION_PROVENANCE_MARKER)
    }

    /// Retention provenance survives parser-generation changes. An older
    /// marker still distinguishes a known empty retained set from legacy
    /// entries that never recorded one, even while the live parser must rebuild.
    fn retention_provenance_marker(&self) -> Option<usize> {
        self.fallback_timestamp_indices
            .iter()
            .copied()
            .filter(|index| *index >= CLAUDE_RETENTION_PROVENANCE_MARKER)
            .min()
    }

    /// Whether this entry is carrying rows the live file may no longer
    /// contain — either an identified retained set, or a pre-provenance entry
    /// that cannot say which of its rows are retained and has to be assumed to
    /// hold some.
    ///
    /// Only meaningful for a namespace [`retained_history_key_filter`] covers;
    /// elsewhere the index vector means something else entirely.
    pub(crate) fn holds_retained_history(&self) -> bool {
        self.is_claude_namespace()
            && (self.retention_provenance_marker().is_none()
                || self
                    .fallback_timestamp_indices
                    .iter()
                    .any(|index| *index < self.messages.len()))
    }

    pub(crate) fn retained_message_keys(&self) -> HashSet<String> {
        if !self.is_claude_namespace() {
            return HashSet::new();
        }
        self.fallback_timestamp_indices
            .iter()
            .filter(|index| **index != CLAUDE_RETENTION_PROVENANCE_MARKER)
            .filter_map(|index| self.messages.get(*index))
            .filter_map(|message| message.dedup_key.clone())
            .collect()
    }

    fn claude_retained_indices(
        messages: &[UnifiedMessage],
        retained_message_keys: &HashSet<String>,
    ) -> Vec<usize> {
        let mut indices: Vec<usize> = messages
            .iter()
            .enumerate()
            .filter_map(|(index, message)| {
                message
                    .dedup_key
                    .as_ref()
                    .is_some_and(|key| retained_message_keys.contains(key))
                    .then_some(index)
            })
            .collect();
        indices.push(CLAUDE_RETENTION_PROVENANCE_MARKER);
        indices
    }

    pub(crate) fn new_with_retained_message_keys(
        identity: CacheIdentity,
        path: &Path,
        fingerprint: SourceFingerprint,
        messages: Vec<UnifiedMessage>,
        retained_message_keys: &HashSet<String>,
    ) -> Self {
        debug_assert_eq!(identity.namespace, ClientId::Claude.as_str());
        let retained_indices = Self::claude_retained_indices(&messages, retained_message_keys);
        Self::new(
            identity,
            path,
            fingerprint,
            messages,
            retained_indices,
            None,
        )
    }

    fn remove_claude_synthetic_placeholders(&mut self) -> bool {
        if !self.is_claude_namespace() {
            return false;
        }
        let retained_keys = self.retained_message_keys();
        // Repairing placeholder rows tells us nothing about which turns are
        // retained, so an entry that arrived without provenance still needs
        // the rebuild afterwards.
        let provenance_marker = self.retention_provenance_marker();
        let changed =
            crate::sessions::claudecode::remove_synthetic_placeholder_messages(&mut self.messages);
        if changed {
            self.fallback_timestamp_indices =
                Self::claude_retained_indices(&self.messages, &retained_keys);
            self.fallback_timestamp_indices
                .retain(|index| *index != CLAUDE_RETENTION_PROVENANCE_MARKER);
            // Sanitation neither discovers retention provenance nor upgrades
            // the parser generation. Preserve whichever marker was recorded.
            if let Some(marker) = provenance_marker {
                self.fallback_timestamp_indices.push(marker);
            }
        }
        changed
    }

    /// A generation older than the record-over-session tool-result merge can
    /// contain an order-dependent scoped billing label. A live source takes the
    /// normal retention-preserving rebuild path. If the source disappeared, the
    /// cache is the only history left, so preserve every row but clear only the
    /// affected scoped identity before repricing it.
    fn remove_legacy_claude_tool_result_billing(&mut self) -> bool {
        if !self.needs_retention_provenance_migration() {
            return false;
        }
        let mut changed = false;
        for message in &mut self.messages {
            let is_tool_result = message
                .dedup_key
                .as_deref()
                .is_some_and(|key| !crate::sessions::claudecode::dedup_key_is_globally_stable(key));
            if is_tool_result && message.billing_identity.id().is_some() {
                message.billing_identity = crate::sessions::BillingIdentity::Unknown;
                changed = true;
            }
        }
        changed
    }

    /// Carry forward keyed messages an entry already on disk holds for this
    /// same path and this one does not.
    ///
    /// Two processes can scan at once — a running TUI and a `tokscale submit`,
    /// say. Each loads the entry, parses, and saves back, and the last writer
    /// replaces the other's entry wholesale. For most namespaces that is
    /// harmless: the loser's messages come from the same bytes and reappear on
    /// the next scan. For a namespace that retains history it is not, because
    /// the messages the loser observed are gone from the live file too, so
    /// nothing will ever put them back.
    ///
    /// Same filter as the parse-time merge: a key that is only unique within
    /// one file must not outlive the bytes that produced it.
    fn absorb_retained_history(&mut self, stored: &CachedSourceEntry) {
        let Some(key_is_globally_stable) = retained_history_key_filter(&self.parser_namespace)
        else {
            return;
        };
        // A stored entry from a different parser version describes a layout
        // this one does not agree with; let the wholesale replace stand.
        if stored.parser_namespace != self.parser_namespace
            || stored.parser_version != self.parser_version
        {
            return;
        }

        let mut keyed_indices: HashMap<String, usize> = self
            .messages
            .iter()
            .enumerate()
            .filter_map(|(index, message)| message.dedup_key.clone().map(|key| (key, index)))
            .collect();
        for message in &stored.messages {
            let Some(key) = message.dedup_key.as_ref() else {
                continue;
            };
            if !key_is_globally_stable(key) {
                continue;
            }
            if let Some(index) = keyed_indices.get(key).copied() {
                crate::sessions::claudecode::merge_message_completeness(
                    &mut self.messages[index],
                    message,
                );
                continue;
            }
            let index = self.messages.len();
            self.messages.push(message.clone());
            // Relative to this writer's current source fingerprint, a row only
            // the stored entry knew about is retained history even if it was
            // live when the concurrent writer observed it.
            self.fallback_timestamp_indices.push(index);
            keyed_indices.insert(key.clone(), index);
        }
    }
}

/// The dedup-key filter for namespaces whose entries carry history the live
/// file may no longer contain, or `None` for namespaces that do not retain
/// history.
///
/// Mirrors the `HistoryRetention` choice each lane makes in `lib.rs`. It has to
/// exist here as well because the save merge is the other place a retained
/// message can be dropped, and it must honor the same contract.
fn retained_history_key_filter(namespace: &str) -> Option<fn(&str) -> bool> {
    (namespace == ClientId::Claude.as_str())
        .then_some(crate::sessions::claudecode::dedup_key_is_globally_stable)
}

/// The envelope is deliberately independent from CachedSourceEntry's binary
/// layout. A parser version can therefore be checked before its payload is
/// deserialized, so (for example) a CodexParseState layout change cannot make
/// Claude's independently sharded cache unreadable.
#[derive(Debug, Serialize, Deserialize)]
struct CachedShardEnvelope {
    format_version: u32,
    parser_namespace: String,
    parser_version: u32,
    payload: Vec<u8>,
}

#[derive(Deserialize)]
struct CachedShardEnvelopeRef<'a> {
    format_version: u32,
    parser_namespace: &'a str,
    parser_version: u32,
    payload: &'a [u8],
}

#[derive(Debug, Clone)]
enum DeletionReason {
    Invalidated(SourceFingerprint),
    Missing,
}

const CACHE_BUCKET_COUNT: usize = 64;

fn bucket_index(key: &CacheKey) -> usize {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    key.hash(&mut hasher);
    (hasher.finish() as usize) & (CACHE_BUCKET_COUNT - 1)
}

fn namespace_slot(namespace: &str) -> Option<usize> {
    if namespace == "synthetic" {
        return Some(ClientId::COUNT);
    }
    ClientId::from_str(namespace).map(|client| client as usize)
}

#[cfg(unix)]
struct KnownExistingPaths<'a>(HashSet<&'a [u8]>);

#[cfg(not(unix))]
struct KnownExistingPaths<'a>(HashSet<CachedPath>, std::marker::PhantomData<&'a ()>);

impl<'a> KnownExistingPaths<'a> {
    fn from_iter<P: AsRef<Path> + ?Sized + 'a>(paths: impl IntoIterator<Item = &'a P>) -> Self {
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            Self(
                paths
                    .into_iter()
                    .map(|path| path.as_ref().as_os_str().as_bytes())
                    .collect(),
            )
        }
        #[cfg(not(unix))]
        {
            Self(
                paths
                    .into_iter()
                    .map(|path| CachedPath::from_path(path.as_ref()))
                    .collect(),
                std::marker::PhantomData,
            )
        }
    }

    fn contains(&self, path: &CachedPath) -> bool {
        #[cfg(unix)]
        {
            self.0.contains(path.0.as_slice())
        }
        #[cfg(not(unix))]
        {
            self.0.contains(path)
        }
    }
}

struct EntrySlot {
    entry: CachedSourceEntry,
    dirty: bool,
}

struct LoadedShardEntry {
    key: CacheKey,
    entry: CachedSourceEntry,
    repaired: bool,
}

enum LoadedShardOutcome {
    Missing,
    Stale,
    Invalid {
        path: PathBuf,
        error: String,
    },
    Loaded {
        migrated: bool,
        missing_keys: Vec<CacheKey>,
        entries: Vec<LoadedShardEntry>,
    },
}

fn open_namespace_shards(namespace: &'static str) -> Option<(File, Vec<(CacheShardKey, PathBuf)>)> {
    let shard_root = cache_shard_dir()?;
    let lock_path = cache_lock_path()?;
    if let Err(error) = ensure_cache_dir(&shard_root) {
        warn_cache_failure_once(
            "source message cache directory is unavailable",
            &shard_root,
            &error,
        );
        return None;
    }
    // The shard directory is now known-usable, which is the point at which
    // the v1 monolith is provably unreachable. Doing it here rather than at
    // startup keeps it off the path of runs that never touch the cache.
    remove_legacy_monolith_cache_once();
    let lock_file = match OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
    {
        Ok(file) => file,
        Err(error) => {
            warn_cache_failure_once(
                "source message cache lock is unavailable",
                &lock_path,
                &error,
            );
            return None;
        }
    };
    if let Err(error) = fs2::FileExt::lock_shared(&lock_file) {
        warn_cache_failure_once("source message cache lock failed", &lock_path, &error);
        return None;
    }

    let parser_dir = shard_root.join(namespace);
    let read_dir = match fs::read_dir(&parser_dir) {
        Ok(read_dir) => read_dir,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return None,
        Err(error) => {
            warn_cache_failure_once(
                "source message cache parser directory is unreadable",
                &parser_dir,
                &error,
            );
            return None;
        }
    };

    let mut shard_files = Vec::new();
    for dir_entry in read_dir.filter_map(Result::ok) {
        let Some(index) = parse_shard_filename(&dir_entry.file_name()) else {
            continue;
        };
        let shard_key = CacheShardKey {
            namespace: namespace.to_string(),
            index,
        };
        shard_files.push((shard_key, dir_entry.path()));
    }
    shard_files.sort_unstable_by_key(|(shard_key, _)| shard_key.index);
    Some((lock_file, shard_files))
}

fn load_shard_file(
    shard_key: CacheShardKey,
    path: PathBuf,
    identity: CacheIdentity,
    known_existing: Option<&KnownExistingPaths<'_>>,
) -> (CacheShardKey, LoadedShardOutcome) {
    debug_assert_eq!(
        path.file_name().and_then(parse_shard_filename),
        Some(shard_key.index)
    );
    let (raw_entries, migrated) = match read_shard(&path, identity) {
        ShardReadStatus::Loaded(entries) => (entries, false),
        ShardReadStatus::Migrated(entries) => (entries, true),
        ShardReadStatus::Missing => return (shard_key, LoadedShardOutcome::Missing),
        ShardReadStatus::Stale => return (shard_key, LoadedShardOutcome::Stale),
        ShardReadStatus::Invalid(error) => {
            return (shard_key, LoadedShardOutcome::Invalid { path, error });
        }
    };

    let mut missing_keys = Vec::new();
    let mut entries = Vec::with_capacity(raw_entries.len());
    for mut entry in raw_entries {
        let key = CacheKey::from_entry(&entry);
        let repaired_billing = entry.remove_legacy_claude_tool_result_billing();
        // Only retained Claude history can outlive a missing source;
        // an ordinary deleted session must stop contributing usage.
        let source_exists = known_existing.is_some_and(|known| known.contains(&key.path))
            || key.path.to_path_buf().exists();
        if !source_exists && !entry.holds_retained_history() {
            missing_keys.push(key);
            continue;
        }
        let repaired_placeholders = entry.remove_claude_synthetic_placeholders();
        entries.push(LoadedShardEntry {
            key,
            entry,
            repaired: repaired_billing || repaired_placeholders,
        });
    }

    (
        shard_key,
        LoadedShardOutcome::Loaded {
            migrated,
            missing_keys,
            entries,
        },
    )
}

/// Namespace-load and dirty/rewrite metadata behind one mutex; entry payloads
/// live in the 64 striped `buckets`.
#[derive(Default)]
struct CacheState {
    /// Namespaces whose shards were already read (or attempted). Recorded even
    /// when the read fails so a broken cache directory cannot make every file
    /// in a lane retry the same I/O.
    loaded_namespaces: HashSet<&'static str>,
    dirty: bool,
    dirty_keys: HashSet<CacheKey>,
    // The on-disk checkpoints each pending observation was derived from.
    zed_observation_bases: HashMap<CacheKey, Option<SourceFingerprint>>,
    deleted_keys: HashMap<CacheKey, DeletionReason>,
    rewrite_shards: HashSet<CacheShardKey>,
}

/// The persisted parse cache, read lazily and drained as it is consumed.
///
/// Both behaviours exist for one reason: a scan's memory must be proportional
/// to what it actually reads, not to everything the machine has ever cached.
/// Loading every namespace up front and keeping every entry alive for the
/// whole scan made a `tokscale` run cost the size of the entire cache plus the
/// size of its own output — a single-message `-c droid` scan peaked at 1.16 GB
/// against a 358 MB cache, and the TUI paid that peak again on every
/// auto-refresh until the process was killed (#1100).
#[cfg(test)]
pub(crate) type TestSourceCachePersistObserver = Arc<dyn Fn() + Send + Sync>;

#[cfg(test)]
thread_local! {
    static TEST_SOURCE_CACHE_PERSIST_OBSERVER: std::cell::RefCell<Option<TestSourceCachePersistObserver>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(crate) struct TestSourceCachePersistObserverGuard(Option<TestSourceCachePersistObserver>);

#[cfg(test)]
pub(crate) fn install_test_source_cache_persist_observer(
    observer: TestSourceCachePersistObserver,
) -> TestSourceCachePersistObserverGuard {
    let previous = TEST_SOURCE_CACHE_PERSIST_OBSERVER.with(|slot| slot.replace(Some(observer)));
    TestSourceCachePersistObserverGuard(previous)
}

#[cfg(test)]
impl Drop for TestSourceCachePersistObserverGuard {
    fn drop(&mut self) {
        let previous = self.0.take();
        TEST_SOURCE_CACHE_PERSIST_OBSERVER.with(|slot| {
            let _ = slot.replace(previous);
        });
    }
}

pub(crate) struct SourceMessageCache {
    state: Mutex<CacheState>,
    /// Striped by key hash; lock order is always `state` -> one bucket.
    buckets: Box<[Mutex<HashMap<CacheKey, EntrySlot>>]>,
    /// Release-stored after a namespace's shards populate `buckets`; Acquire-read by warm `take()`.
    loaded_slots: [AtomicBool; ClientId::COUNT + 1],
    /// `false` for [`SourceCachePolicy::InMemory`] callers, who must never
    /// touch the on-disk shards.
    persistent: bool,
}

impl Default for SourceMessageCache {
    fn default() -> Self {
        Self::new(false)
    }
}

// A shard can be as large as `MAX_CACHE_SHARD_BYTES`, and one transaction
// temporarily holds decoded entries plus a serialized envelope. Keep at most
// two such transactions in flight: this preserves the cache's bounded-memory
// design while still overlapping the F_FULLFSYNC barriers that dominate cold
// saves on Apple filesystems.
//
// Windows stays serial. Each transaction executes both `FlushFileBuffers` and
// a write-through `MoveFileExW`. In the #1446 Windows CI comparison, enabling
// overlap coincided with the integration suite taking more than twice as long
// and unrelated child-process smoke tests moving from about 10s to 50s. It did
// not reveal a sharing or atomicity failure -- all shard round-trip/concurrency
// tests passed -- so retaining the established serial I/O is the safe default.
#[cfg(not(windows))]
const MAX_PARALLEL_SHARD_SAVE_LANES: usize = 2;
#[cfg(windows)]
const MAX_PARALLEL_SHARD_SAVE_LANES: usize = 1;

fn run_shard_save_batch<T, R, F>(items: Vec<T>, persist: F) -> Vec<R>
where
    T: Send,
    R: Send,
    F: Fn(T) -> R + Sync + Send,
{
    let lane_count = items.len().min(MAX_PARALLEL_SHARD_SAVE_LANES);
    if lane_count == 0 {
        return Vec::new();
    }

    let mut lanes: Vec<Vec<(usize, T)>> = (0..lane_count).map(|_| Vec::new()).collect();
    for (index, item) in items.into_iter().enumerate() {
        lanes[index % lane_count].push((index, item));
    }

    let mut indexed_results: Vec<(usize, R)> = lanes
        .into_par_iter()
        .flat_map_iter(|lane| lane.into_iter().map(|(index, item)| (index, persist(item))))
        .collect();
    indexed_results.sort_unstable_by_key(|(index, _)| *index);
    indexed_results
        .into_iter()
        .map(|(_, result)| result)
        .collect()
}

impl SourceMessageCache {
    fn new(persistent: bool) -> Self {
        let buckets = (0..CACHE_BUCKET_COUNT)
            .map(|_| Mutex::new(HashMap::new()))
            .collect::<Vec<_>>()
            .into_boxed_slice();
        Self {
            state: Mutex::new(CacheState::default()),
            buckets,
            loaded_slots: std::array::from_fn(|_| AtomicBool::new(false)),
            persistent,
        }
    }

    /// Opens the persistent cache without reading any shard.
    ///
    /// Shards are read per namespace on first access, so a scan that only
    /// looks at one client never deserializes another client's history.
    pub(crate) fn load() -> Self {
        Self::new(true)
    }

    fn state(&self) -> std::sync::MutexGuard<'_, CacheState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn bucket(&self, key: &CacheKey) -> std::sync::MutexGuard<'_, HashMap<CacheKey, EntrySlot>> {
        self.buckets[bucket_index(key)]
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn is_namespace_loaded_fast(&self, namespace: &str) -> bool {
        namespace_slot(namespace)
            .is_some_and(|slot| self.loaded_slots[slot].load(Ordering::Acquire))
    }

    fn mark_namespace_loaded(&self, namespace: &str) {
        if let Some(slot) = namespace_slot(namespace) {
            self.loaded_slots[slot].store(true, Ordering::Release);
        }
    }

    fn apply_loaded_shard(
        state: &mut CacheState,
        shard_key: CacheShardKey,
        outcome: LoadedShardOutcome,
        mut insert_entry: impl FnMut(CacheKey, EntrySlot) -> bool,
    ) {
        match outcome {
            LoadedShardOutcome::Missing => {}
            LoadedShardOutcome::Stale => {
                state.rewrite_shards.insert(shard_key);
                state.dirty = true;
            }
            LoadedShardOutcome::Invalid { path, error } => {
                warn_cache_failure_once("source message cache shard is invalid", &path, &error);
                state.rewrite_shards.insert(shard_key);
                state.dirty = true;
            }
            LoadedShardOutcome::Loaded {
                migrated,
                missing_keys,
                entries,
            } => {
                if migrated {
                    state.rewrite_shards.insert(shard_key);
                    state.dirty = true;
                }
                for key in missing_keys {
                    state.deleted_keys.insert(key, DeletionReason::Missing);
                    state.dirty = true;
                }
                for loaded_entry in entries {
                    // This scan already produced (or deleted) something for
                    // this source, and that is newer than the bytes on disk.
                    if state.dirty_keys.contains(&loaded_entry.key)
                        || state.deleted_keys.contains_key(&loaded_entry.key)
                    {
                        continue;
                    }
                    let repaired_key = loaded_entry.repaired.then(|| loaded_entry.key.clone());
                    let slot = EntrySlot {
                        entry: loaded_entry.entry,
                        dirty: loaded_entry.repaired,
                    };
                    if !insert_entry(loaded_entry.key, slot) {
                        continue;
                    }
                    if let Some(key) = repaired_key {
                        // Do not bump Claude's parser version here: compacted
                        // transcripts rely on cached assistant history that a
                        // full invalidation cannot recover. Persist only the
                        // safe in-place repairs; live sources still rebuild
                        // normally.
                        state.dirty_keys.insert(key);
                        state.dirty = true;
                    }
                }
            }
        }
    }

    fn insert_if_vacant(
        bucket: &mut HashMap<CacheKey, EntrySlot>,
        key: CacheKey,
        slot: EntrySlot,
    ) -> bool {
        match bucket.entry(key) {
            std::collections::hash_map::Entry::Vacant(vacant) => {
                vacant.insert(slot);
                true
            }
            std::collections::hash_map::Entry::Occupied(_) => false,
        }
    }

    /// Preloads `namespace`'s shards in parallel before a `par_iter()` lane;
    /// empty `known_existing` is a no-op to preserve lazy loading (#1100).
    pub(crate) fn preload_namespace<'a, P: AsRef<Path> + ?Sized + 'a>(
        &mut self,
        namespace: &'static str,
        known_existing: impl IntoIterator<Item = &'a P>,
    ) {
        if !self.persistent {
            return;
        }
        let mut known_iter = known_existing.into_iter().peekable();
        if known_iter.peek().is_none() {
            return;
        }
        let state = self.state.get_mut().unwrap_or_else(|p| p.into_inner());
        if !state.loaded_namespaces.insert(namespace) {
            return;
        }
        let Some(identity) = CacheIdentity::current_for_namespace(namespace) else {
            return;
        };
        let Some((lock_file, shard_files)) = open_namespace_shards(namespace) else {
            self.mark_namespace_loaded(namespace);
            return;
        };
        if shard_files.is_empty() {
            drop(lock_file);
            self.mark_namespace_loaded(namespace);
            return;
        }

        let known = KnownExistingPaths::from_iter(known_iter);
        let loaded_shards: Vec<_> = shard_files
            .into_par_iter()
            .map(|(shard_key, path)| load_shard_file(shard_key, path, identity, Some(&known)))
            .collect();
        drop(lock_file);

        let buckets = &mut self.buckets;
        for (shard_key, outcome) in loaded_shards {
            Self::apply_loaded_shard(state, shard_key, outcome, |key, slot| {
                let bucket = buckets[bucket_index(&key)]
                    .get_mut()
                    .unwrap_or_else(|p| p.into_inner());
                Self::insert_if_vacant(bucket, key, slot)
            });
        }
        self.mark_namespace_loaded(namespace);
    }

    /// Reads `namespace`'s shards into the cache the first time it is needed.
    ///
    /// Missing-source pruning happens here rather than in one pass over the
    /// whole cache, so it stays scoped to the namespaces this scan touched.
    fn ensure_namespace_loaded(&self, state: &mut CacheState, namespace: &'static str) {
        if !self.persistent || !state.loaded_namespaces.insert(namespace) {
            return;
        }
        let Some(identity) = CacheIdentity::current_for_namespace(namespace) else {
            return;
        };
        if let Some((_lock_file, shard_files)) = open_namespace_shards(namespace) {
            for (shard_key, path) in shard_files {
                let (shard_key, outcome) = load_shard_file(shard_key, path, identity, None);
                Self::apply_loaded_shard(state, shard_key, outcome, |key, slot| {
                    let mut bucket = self.bucket(&key);
                    Self::insert_if_vacant(&mut bucket, key, slot)
                });
            }
        }
        self.mark_namespace_loaded(namespace);
    }

    #[cfg(test)]
    fn load_all_namespaces(&self, state: &mut CacheState) {
        for identity in CacheIdentity::all() {
            self.ensure_namespace_loaded(state, identity.namespace);
        }
    }

    pub(crate) fn insert(&mut self, entry: CachedSourceEntry) {
        let key = CacheKey::from_entry(&entry);
        let state = self.state.get_mut().unwrap_or_else(|p| p.into_inner());
        let bucket = self.buckets[bucket_index(&key)]
            .get_mut()
            .unwrap_or_else(|p| p.into_inner());
        if entry.parser_namespace == CacheIdentity::zed_observed().namespace {
            state
                .zed_observation_bases
                .entry(key.clone())
                .or_insert_with(|| bucket.get(&key).map(|slot| slot.entry.fingerprint.clone()));
        }
        bucket.insert(key.clone(), EntrySlot { entry, dirty: true });
        state.deleted_keys.remove(&key);
        state.dirty_keys.insert(key);
        state.dirty = true;
    }

    /// Claude cache entries can be the only surviving copy of compacted
    /// history, including after the original transcript disappears.
    pub(crate) fn missing_claude_history(&self, roots: &[PathBuf]) -> Vec<CachedSourceEntry> {
        let mut state = self.state();
        self.ensure_namespace_loaded(&mut state, ClientId::Claude.as_str());
        let mut entries = Vec::new();
        for bucket in &self.buckets {
            let bucket = bucket.lock().unwrap_or_else(|p| p.into_inner());
            entries.extend(
                bucket
                    .values()
                    .map(|slot| &slot.entry)
                    .filter(|entry| {
                        entry.holds_retained_history()
                            && !entry.path.to_path_buf().exists()
                            && roots
                                .iter()
                                .any(|root| entry.path.to_path_buf().starts_with(root))
                    })
                    .cloned(),
            );
        }
        entries.sort_by_key(|entry| entry.path.to_path_buf());
        entries
    }

    /// Reads an entry without disturbing the cache's copy.
    ///
    /// Production scans use [`Self::take`]; this exists so tests can assert on
    /// what a load produced without consuming it.
    #[cfg(test)]
    pub(crate) fn get(&self, identity: CacheIdentity, path: &Path) -> Option<CachedSourceEntry> {
        let key = CacheKey::new(identity, path);
        if self.persistent && !self.is_namespace_loaded_fast(identity.namespace) {
            let mut state = self.state();
            self.ensure_namespace_loaded(&mut state, identity.namespace);
        }
        self.bucket(&key)
            .get(&key)
            .map(|slot| &slot.entry)
            .filter(|entry| entry.matches_identity(identity))
            .cloned()
    }

    /// Hands the entry for `path` to its one consumer, moving the message
    /// payload out of the cache and leaving the entry's metadata behind.
    ///
    /// Every source is looked up at most once per scan, and
    /// [`Self::save_if_dirty`] re-reads each shard it rewrites from disk and
    /// only overlays the entries this scan marked dirty — so a clean entry's
    /// messages are never needed again in memory, and releasing them here is
    /// what keeps a scan from holding the whole cache and its own output at
    /// the same time.
    ///
    /// Two cases keep their payload:
    ///
    /// * An entry that is actually carrying retained history (see
    ///   [`CachedSourceEntry::holds_retained_history`]) holds messages the live
    ///   file no longer contains, and the cache is the only copy. A second
    ///   lookup of a drained entry would look like a cold source and re-derive
    ///   history from the live bytes alone, retiring rows that can never come
    ///   back (#994). An entry in the same namespace whose retained set is
    ///   empty is fully reproducible from the live bytes, so it drains like any
    ///   other.
    /// * An entry already marked dirty is written back from memory by
    ///   `save_if_dirty`, so its payload has to still be there.
    pub(crate) fn take(&self, identity: CacheIdentity, path: &Path) -> Option<CachedSourceEntry> {
        let key = CacheKey::new(identity, path);
        if self.persistent && !self.is_namespace_loaded_fast(identity.namespace) {
            let mut state = self.state();
            self.ensure_namespace_loaded(&mut state, identity.namespace);
        }
        let retains_history = retained_history_key_filter(identity.namespace).is_some();
        let mut bucket = self.bucket(&key);
        let slot = bucket.get_mut(&key)?;
        if !slot.entry.matches_identity(identity) {
            return None;
        }
        if slot.dirty || (retains_history && slot.entry.holds_retained_history()) {
            return Some(slot.entry.clone());
        }
        Some(slot.entry.take_payload())
    }

    pub(crate) fn remove(&mut self, identity: CacheIdentity, path: &Path) {
        self.invalidate(identity, path);
    }

    /// Retire a failed read from a parallel loader using the same lock order
    /// as `take` (`state` -> `bucket`). Persistence stays in the normal bounded
    /// lane flush.
    pub(crate) fn invalidate(&self, identity: CacheIdentity, path: &Path) {
        let key = CacheKey::new(identity, path);
        // Load first: an invalidation has to record the fingerprint it is
        // replacing, and an unread namespace holds no entry to record.
        let mut state = self.state();
        self.ensure_namespace_loaded(&mut state, identity.namespace);
        let removed = self.bucket(&key).remove(&key);
        if let Some(slot) = removed {
            state.dirty_keys.remove(&key);
            state.zed_observation_bases.remove(&key);
            state
                .deleted_keys
                .insert(key, DeletionReason::Invalidated(slot.entry.fingerprint));
            state.dirty = true;
        }
    }

    #[cfg(test)]
    pub(crate) fn loaded_namespace_count(&self) -> usize {
        self.state().loaded_namespaces.len()
    }

    #[cfg(test)]
    pub(crate) fn namespace_is_loaded(&self, namespace: &str) -> bool {
        self.state().loaded_namespaces.contains(namespace)
    }

    /// Whether the cache is holding a husk: an entry it still knows about
    /// whose messages were handed to their consumer.
    #[cfg(test)]
    pub(crate) fn entry_messages_released(&self, identity: CacheIdentity, path: &Path) -> bool {
        let key = CacheKey::new(identity, path);
        self.bucket(&key)
            .get(&key)
            .is_some_and(|slot| slot.entry.messages.is_empty())
    }

    #[cfg(test)]
    pub(crate) fn entry_fingerprint(
        &self,
        identity: CacheIdentity,
        path: &Path,
    ) -> Option<SourceFingerprint> {
        let key = CacheKey::new(identity, path);
        self.bucket(&key)
            .get(&key)
            .map(|slot| slot.entry.fingerprint.clone())
    }

    #[cfg(test)]
    pub(crate) fn entry_count(&self) -> usize {
        self.all_entries().len()
    }

    #[cfg(test)]
    fn is_dirty(&self) -> bool {
        self.state().dirty
    }

    #[cfg(test)]
    fn has_rewrite_shard(&self, shard: &CacheShardKey) -> bool {
        let mut state = self.state();
        self.load_all_namespaces(&mut state);
        state.rewrite_shards.contains(shard)
    }

    /// Every entry this cache currently holds, loading every namespace first.
    #[cfg(test)]
    pub(crate) fn all_entries(&self) -> Vec<CachedSourceEntry> {
        let mut state = self.state();
        self.load_all_namespaces(&mut state);
        let mut entries = Vec::new();
        for bucket in &self.buckets {
            let bucket = bucket.lock().unwrap_or_else(|p| p.into_inner());
            entries.extend(bucket.values().map(|slot| slot.entry.clone()));
        }
        entries
    }

    #[cfg(test)]
    pub(crate) fn prune_missing_files(&mut self) {
        let mut state = self.state();
        self.load_all_namespaces(&mut state);
        let mut removed_keys = Vec::new();
        for bucket in &self.buckets {
            let mut bucket = bucket.lock().unwrap_or_else(|p| p.into_inner());
            let missing: Vec<CacheKey> = bucket
                .keys()
                .filter(|key| !key.path.to_path_buf().exists())
                .cloned()
                .collect();
            for key in missing {
                bucket.remove(&key);
                removed_keys.push(key);
            }
        }

        for key in removed_keys {
            state.dirty_keys.remove(&key);
            state.zed_observation_bases.remove(&key);
            state.deleted_keys.insert(key, DeletionReason::Missing);
            state.dirty = true;
        }
    }

    pub(crate) fn save_if_dirty(&mut self) {
        self.save_if_dirty_with_limit(MAX_CACHE_SHARD_BYTES);
    }

    fn save_if_dirty_with_limit(&mut self, max_shard_bytes: u64) {
        #[cfg(test)]
        let persist_observer =
            TEST_SOURCE_CACHE_PERSIST_OBSERVER.with(|slot| slot.borrow().clone());
        let state = self.state.get_mut().unwrap_or_else(|p| p.into_inner());
        if !state.dirty {
            return;
        }
        #[cfg(test)]
        if let Some(observer) = persist_observer {
            observer();
        }

        let Some(shard_root) = cache_shard_dir() else {
            return;
        };
        if let Err(error) = ensure_cache_dir(&shard_root) {
            warn_cache_failure_once(
                "source message cache directory is unavailable",
                &shard_root,
                &error,
            );
            return;
        }
        let Some(lock_path) = cache_lock_path() else {
            return;
        };
        let lock_file = match OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)
        {
            Ok(file) => file,
            Err(error) => {
                warn_cache_failure_once(
                    "source message cache lock is unavailable",
                    &lock_path,
                    &error,
                );
                return;
            }
        };
        if let Err(error) = fs2::FileExt::lock_exclusive(&lock_file) {
            warn_cache_failure_once("source message cache lock failed", &lock_path, &error);
            return;
        }

        // Bucket dirty and deleted keys by shard up front. CacheKey::shard()
        // computes a SHA-256 digest, so grouping once keeps hashing at O(keys).
        // The previous per-shard `.filter(|k| k.shard() == shard_key)` recomputed
        // that digest for every key on every shard — O(shards * keys) — which
        // dominated cold-cache builds (hundreds of shards * tens of thousands of
        // files re-hashed).
        let mut dirty_by_shard: HashMap<CacheShardKey, Vec<CacheKey>> = HashMap::new();
        for key in &state.dirty_keys {
            dirty_by_shard
                .entry(key.shard())
                .or_default()
                .push(key.clone());
        }
        let mut deleted_by_shard: HashMap<CacheShardKey, Vec<(CacheKey, DeletionReason)>> =
            HashMap::new();
        for (key, reason) in &state.deleted_keys {
            deleted_by_shard
                .entry(key.shard())
                .or_default()
                .push((key.clone(), reason.clone()));
        }

        let mut affected_shards = state.rewrite_shards.clone();
        affected_shards.extend(dirty_by_shard.keys().cloned());
        affected_shards.extend(deleted_by_shard.keys().cloned());

        // Prepare namespace directories before entering the parallel batch. Each
        // worker then owns one distinct final path while the cross-process lock
        // remains held for the complete read/merge/replace transaction.
        let mut prepared_namespaces = HashSet::new();
        let mut unavailable_namespaces = HashSet::new();
        let mut shard_jobs = Vec::with_capacity(affected_shards.len());
        for shard_key in affected_shards {
            let Some(identity) = CacheIdentity::current_for_namespace(&shard_key.namespace) else {
                continue;
            };
            if unavailable_namespaces.contains(identity.namespace) {
                continue;
            }
            if prepared_namespaces.insert(identity.namespace) {
                let parser_dir = shard_root.join(identity.namespace);
                if let Err(error) = ensure_cache_dir(&parser_dir) {
                    warn_cache_failure_once(
                        "source message cache parser directory is unavailable",
                        &parser_dir,
                        &error,
                    );
                    unavailable_namespaces.insert(identity.namespace);
                    continue;
                }
            }
            let final_path = shard_path(&shard_root, &shard_key);
            shard_jobs.push((shard_key, identity, final_path));
        }

        let buckets = &self.buckets;
        let zed_observation_bases = &state.zed_observation_bases;
        let shard_results =
            run_shard_save_batch(shard_jobs, |(shard_key, identity, final_path)| {
                let mut merged_entries: HashMap<CacheKey, CachedSourceEntry> =
                    match read_shard_with_limit(&final_path, identity, max_shard_bytes) {
                        ShardReadStatus::Loaded(entries) | ShardReadStatus::Migrated(entries) => {
                            entries
                                .into_iter()
                                .filter(|entry| entry.identity_is_current())
                                .map(|entry| (CacheKey::from_entry(&entry), entry))
                                .filter(|(key, _)| key.shard_index() == shard_key.index)
                                .collect()
                        }
                        ShardReadStatus::Missing | ShardReadStatus::Stale => HashMap::new(),
                        ShardReadStatus::Invalid(error) => {
                            warn_cache_failure_once(
                                "source message cache shard is invalid",
                                &final_path,
                                &error,
                            );
                            // Preserve unreadable historical bytes and keep this shard dirty.
                            return (shard_key, final_path, Err(std::io::Error::other(error)));
                        }
                    };

                if let Some(deleted) = deleted_by_shard.get(&shard_key) {
                    for (key, reason) in deleted {
                        let should_remove = match reason {
                            DeletionReason::Missing => !key.path.to_path_buf().exists(),
                            DeletionReason::Invalidated(expected) => merged_entries
                                .get(key)
                                .is_some_and(|entry| entry.fingerprint == *expected),
                        };
                        if should_remove {
                            merged_entries.remove(key);
                        }
                    }
                }
                if let Some(dirty) = dirty_by_shard.get(&shard_key) {
                    for key in dirty {
                        let entry = buckets[bucket_index(key)]
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .get(key)
                            .map(|slot| slot.entry.clone());
                        if let Some(mut entry) = entry {
                            let stored = merged_entries.get(key);
                            if let Some(stored) =
                                stored.filter(|_| identity == CacheIdentity::zed_observed())
                            {
                                let keep_stored = if stored.fingerprint == entry.fingerprint {
                                    stored.messages.len() >= entry.messages.len()
                                } else {
                                    // If another save advanced the baseline, only
                                    // replace it with a snapshot that is still live.
                                    // With no competing save, preserve the observed
                                    // balance even if Zed has since updated the DB.
                                    zed_observation_bases.get(key).and_then(Option::as_ref)
                                        != Some(&stored.fingerprint)
                                        && !matches!(
                                            SourceFingerprint::check_sqlite_path(
                                                &entry.path.to_path_buf(),
                                                Some(&entry.fingerprint),
                                            ),
                                            Some(FingerprintStatus::Unchanged)
                                        )
                                };
                                if keep_stored {
                                    continue;
                                }
                            }
                            // Another process holding the lock before us may have
                            // stored history for this same path that our in-memory
                            // entry never saw. Union it in rather than replacing
                            // wholesale — see `absorb_retained_history`.
                            if let Some(stored) = stored {
                                // A Droid allocation depends on what earlier scans
                                // saw. Keep a concurrent writer's same snapshot,
                                // and reject an older scan if the source changed
                                // again before it acquired the shard lock.
                                if identity.namespace == ClientId::Droid.as_str()
                                    && (entry.fingerprint == stored.fingerprint
                                        || !matches!(
                                            SourceFingerprint::check_droid_path_samples_only(
                                                &key.path.to_path_buf(),
                                                Some(&entry.fingerprint),
                                            ),
                                            Some(FingerprintStatus::Unchanged)
                                        ))
                                {
                                    continue;
                                }
                                entry.absorb_retained_history(stored);
                            }
                            entry.remove_claude_synthetic_placeholders();
                            merged_entries.insert(key.clone(), entry);
                        }
                    }
                }

                let mut entries: Vec<CachedSourceEntry> = merged_entries.into_values().collect();
                entries.sort_by_key(|left| left.path.to_path_buf());
                let result =
                    write_shard_with_limit(&final_path, identity, &entries, max_shard_bytes);
                #[cfg(test)]
                if result.is_ok() {
                    abort_source_cache_save_after_first_committed_shard();
                }
                (shard_key, final_path, result)
            });

        let mut successful_shards = HashSet::new();
        for (shard_key, final_path, result) in shard_results {
            match result {
                Ok(()) => {
                    successful_shards.insert(shard_key);
                }
                Err(error) => {
                    warn_cache_failure_once(
                        "source message cache shard could not be saved; future scans may remain cold",
                        &final_path,
                        &error,
                    );
                }
            }
        }

        for shard_key in &successful_shards {
            if let Some(keys) = dirty_by_shard.get(shard_key) {
                for key in keys {
                    state.dirty_keys.remove(key);
                    state.zed_observation_bases.remove(key);
                    if let Some(slot) = self.buckets[bucket_index(key)]
                        .get_mut()
                        .unwrap_or_else(|p| p.into_inner())
                        .get_mut(key)
                    {
                        slot.dirty = false;
                    }
                }
            }
            if let Some(deleted) = deleted_by_shard.get(shard_key) {
                for (key, _) in deleted {
                    state.deleted_keys.remove(key);
                }
            }
            state.rewrite_shards.remove(shard_key);
        }
        state.dirty = !(state.dirty_keys.is_empty()
            && state.deleted_keys.is_empty()
            && state.rewrite_shards.is_empty());
    }
}

fn shard_filename(index: usize) -> String {
    format!("shard-{index:02x}.bin")
}

fn parse_shard_filename(filename: &std::ffi::OsStr) -> Option<usize> {
    let filename = filename.to_str()?;
    let encoded = filename.strip_prefix("shard-")?.strip_suffix(".bin")?;
    let index = usize::from_str_radix(encoded, 16).ok()?;
    (index < CACHE_SHARD_COUNT).then_some(index)
}

fn shard_path(root: &Path, key: &CacheShardKey) -> PathBuf {
    root.join(&key.namespace).join(shard_filename(key.index))
}

enum ShardReadStatus {
    Missing,
    Stale,
    Invalid(String),
    Loaded(Vec<CachedSourceEntry>),
    Migrated(Vec<CachedSourceEntry>),
}

fn read_shard(path: &Path, identity: CacheIdentity) -> ShardReadStatus {
    read_shard_with_limit(path, identity, MAX_CACHE_SHARD_BYTES)
}

/// Every legacy format that predates the 1-hour split migrates through here.
/// An old generation forces a live reparse without discarding the distinction
/// between a known empty retained set and unknowable pre-provenance history.
fn migrated_shard(mut entries: Vec<CachedSourceEntry>) -> ShardReadStatus {
    for entry in &mut entries {
        if entry.is_claude_namespace() {
            for index in &mut entry.fallback_timestamp_indices {
                if *index == CLAUDE_RETENTION_PROVENANCE_MARKER {
                    *index = usize::MAX; // Retention generation 1 needs a rebuild.
                }
            }
        }
    }
    ShardReadStatus::Migrated(entries)
}

fn read_shard_with_limit(
    path: &Path,
    identity: CacheIdentity,
    max_shard_bytes: u64,
) -> ShardReadStatus {
    let status = validate_shard_entries(
        read_shard_with_limit_unchecked(path, identity, max_shard_bytes),
        identity,
        path,
    );
    if !matches!(status, ShardReadStatus::Stale)
        || identity.namespace != ClientId::Droid.as_str()
        || identity.parser_version != 11
    {
        return status;
    }

    // An upgraded CLI may first see a live transcript after it crossed the
    // size ceiling. Preserve its last observed allocation if the previous
    // parser could read the transcript. Older oversized entries only hold
    // the last settings mtime and must instead be reconstructed.
    let previous = CacheIdentity {
        parser_version: 10,
        ..identity
    };
    match validate_shard_entries(
        read_shard_with_limit_unchecked(path, previous, max_shard_bytes),
        previous,
        path,
    ) {
        ShardReadStatus::Loaded(mut entries) | ShardReadStatus::Migrated(mut entries) => {
            entries.retain(|entry| {
                entry
                    .fingerprint
                    .droid_transcript_size()
                    .is_some_and(|size| size <= crate::sessions::droid::MAX_TRANSCRIPT_BYTES)
            });
            for entry in &mut entries {
                entry.parser_version = identity.parser_version;
            }
            ShardReadStatus::Migrated(entries)
        }
        ShardReadStatus::Invalid(error) => ShardReadStatus::Invalid(error),
        _ => status,
    }
}

fn validate_shard_entries(
    status: ShardReadStatus,
    identity: CacheIdentity,
    path: &Path,
) -> ShardReadStatus {
    let (entries, migrated) = match status {
        ShardReadStatus::Loaded(entries) => (entries, false),
        ShardReadStatus::Migrated(entries) => (entries, true),
        status => return status,
    };
    let mut keys = HashSet::with_capacity(entries.len());
    let shard_index = path.file_name().and_then(parse_shard_filename);
    for entry in &entries {
        if !entry.matches_identity(identity) {
            return ShardReadStatus::Invalid(format!(
                "cache entry identity does not match its {} envelope",
                identity.namespace
            ));
        }
        let key = CacheKey::from_entry(entry);
        if shard_index.is_some_and(|index| key.shard_index() != index) {
            return ShardReadStatus::Invalid(format!(
                "cache entry for {} is stored in the wrong shard",
                entry.path.to_path_buf().display()
            ));
        }
        if !keys.insert(key) {
            return ShardReadStatus::Invalid(format!(
                "duplicate cache entry for {}",
                entry.path.to_path_buf().display()
            ));
        }
        if entry.is_claude_namespace()
            && entry.fallback_timestamp_indices.iter().any(|index| {
                *index >= entry.messages.len() && *index < CLAUDE_RETENTION_PROVENANCE_MARKER
            })
        {
            return ShardReadStatus::Invalid(format!(
                "Claude retained-history index is out of bounds for {}",
                entry.path.to_path_buf().display()
            ));
        }
    }
    if migrated {
        ShardReadStatus::Migrated(entries)
    } else {
        ShardReadStatus::Loaded(entries)
    }
}

fn read_shard_with_limit_unchecked(
    path: &Path,
    identity: CacheIdentity,
    max_shard_bytes: u64,
) -> ShardReadStatus {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return ShardReadStatus::Missing;
        }
        Err(error) => return ShardReadStatus::Invalid(error.to_string()),
    };
    let metadata = match file.metadata() {
        Ok(metadata) => metadata,
        Err(error) => return ShardReadStatus::Invalid(error.to_string()),
    };
    if metadata.len() > max_shard_bytes {
        return ShardReadStatus::Invalid(format!(
            "{} bytes exceeds the {}-byte shard limit",
            metadata.len(),
            max_shard_bytes
        ));
    }

    let initial_cap = usize::try_from(metadata.len().saturating_add(1))
        .unwrap_or(usize::MAX)
        .min(4 * 1024 * 1024);
    let mut bytes = Vec::with_capacity(initial_cap);
    if let Err(error) = file
        .take(max_shard_bytes.saturating_add(1))
        .read_to_end(&mut bytes)
    {
        return ShardReadStatus::Invalid(error.to_string());
    }
    if (bytes.len() as u64) > max_shard_bytes {
        return ShardReadStatus::Invalid(format!(
            "{} bytes exceeds the {}-byte shard limit",
            bytes.len(),
            max_shard_bytes
        ));
    }

    let envelope: CachedShardEnvelopeRef<'_> = match bincode::options()
        .with_limit(max_shard_bytes)
        .allow_trailing_bytes()
        .deserialize(&bytes)
    {
        Ok(envelope) => envelope,
        Err(error) => return ShardReadStatus::Invalid(error.to_string()),
    };
    if envelope.parser_namespace != identity.namespace
        || envelope.parser_version != identity.parser_version
    {
        return ShardReadStatus::Stale;
    }

    if identity.namespace == ClientId::Grok.as_str() && identity.parser_version >= 12 {
        if envelope.format_version != GROK_CACHE_FORMAT_VERSION {
            return ShardReadStatus::Stale;
        }
        type GrokWireEntry = (CachedSourceEntry, Option<i64>);
        return match bincode::options()
            .with_limit(max_shard_bytes)
            .deserialize::<Vec<GrokWireEntry>>(envelope.payload)
        {
            Ok(entries) => ShardReadStatus::Loaded(
                entries
                    .into_iter()
                    .map(|(mut entry, updated_at)| {
                        for message in &mut entry.messages {
                            message.grok_snapshot_updated_at = updated_at;
                        }
                        entry
                    })
                    .collect(),
            ),
            Err(error) => ShardReadStatus::Invalid(error.to_string()),
        };
    }

    if identity.namespace == ClientId::Codex.as_str() && identity.parser_version >= 21 {
        if envelope.format_version != CODEX_CACHE_FORMAT_VERSION {
            return ShardReadStatus::Stale;
        }
        type CodexWireEntry = (CachedSourceEntry, Vec<Option<String>>);
        return match bincode::options()
            .with_limit(max_shard_bytes)
            .deserialize::<Vec<CodexWireEntry>>(envelope.payload)
        {
            Ok(entries) => {
                let mut restored = Vec::with_capacity(entries.len());
                for (mut entry, ids) in entries {
                    if entry.messages.len() != ids.len() {
                        return ShardReadStatus::Invalid(
                            "Codex response ID length mismatch".into(),
                        );
                    }
                    for (message, id) in entry.messages.iter_mut().zip(ids) {
                        message.codex_response_id = id;
                    }
                    restored.push(entry);
                }
                ShardReadStatus::Loaded(restored)
            }
            Err(error) => ShardReadStatus::Invalid(error.to_string()),
        };
    }

    if identity.namespace == ClientId::Droid.as_str() && identity.parser_version >= 11 {
        if envelope.format_version != DROID_CACHE_FORMAT_VERSION {
            return ShardReadStatus::Stale;
        }
        type DroidWireEntry = (
            CachedSourceEntry,
            Option<crate::sessions::droid::DroidCheckpoint>,
        );
        return match bincode::options()
            .with_limit(max_shard_bytes)
            .deserialize::<Vec<DroidWireEntry>>(envelope.payload)
        {
            Ok(entries) => {
                let mut restored = Vec::with_capacity(entries.len());
                for (mut entry, checkpoint) in entries {
                    entry.droid_checkpoint = checkpoint;
                    if let Some(checkpoint) = checkpoint {
                        if checkpoint.pending_messages > entry.messages.len()
                            || entry
                                .fingerprint
                                .droid_transcript_size()
                                .is_none_or(|size| checkpoint.accrued_offset > size)
                        {
                            return ShardReadStatus::Invalid(
                                "Droid checkpoint is out of bounds".into(),
                            );
                        }
                    }
                    restored.push(entry);
                }
                ShardReadStatus::Loaded(restored)
            }
            Err(error) => ShardReadStatus::Invalid(error.to_string()),
        };
    }

    if identity.namespace == ClientId::Copilot.as_str() {
        if envelope.format_version != COPILOT_CACHE_FORMAT_VERSION {
            return ShardReadStatus::Stale;
        }
        type CopilotWireEntry = (
            CachedSourceEntry,
            Vec<(
                Option<crate::sessions::copilot::CopilotContextProvenance>,
                bool,
                Option<crate::sessions::copilot::CopilotRequestEvidence>,
            )>,
        );
        return match bincode::options()
            .with_limit(max_shard_bytes)
            .deserialize::<Vec<CopilotWireEntry>>(envelope.payload)
        {
            Ok(entries) => {
                let mut restored = Vec::with_capacity(entries.len());
                for (mut entry, contexts) in entries {
                    if entry.messages.len() != contexts.len() {
                        return ShardReadStatus::Invalid("Copilot context length mismatch".into());
                    }
                    for (message, (context, incomplete, request)) in
                        entry.messages.iter_mut().zip(contexts)
                    {
                        message.copilot_context = context;
                        message.cache_hit_rate_incomplete = incomplete;
                        message.copilot_request = request;
                    }
                    restored.push(entry);
                }
                ShardReadStatus::Loaded(restored)
            }
            Err(error) => ShardReadStatus::Invalid(error.to_string()),
        };
    }

    let is_hindsight = identity.namespace == ClientId::Hindsight.as_str();
    if is_hindsight || identity.namespace == ClientId::Gemini.as_str() {
        let expected_version = if is_hindsight {
            HINDSIGHT_CACHE_FORMAT_VERSION
        } else {
            GEMINI_CACHE_FORMAT_VERSION
        };
        if envelope.format_version != expected_version {
            return ShardReadStatus::Stale;
        }
        return match bincode::options()
            .with_limit(max_shard_bytes)
            .deserialize::<Vec<(CachedSourceEntry, Vec<bool>)>>(envelope.payload)
        {
            Ok(entries) => {
                let mut restored = Vec::with_capacity(entries.len());
                for (mut entry, flags) in entries {
                    if entry.messages.len() != flags.len() {
                        return ShardReadStatus::Invalid(
                            "Message provenance length mismatch".into(),
                        );
                    }
                    for (message, flag) in entry.messages.iter_mut().zip(flags) {
                        if is_hindsight {
                            message.cache_hit_rate_incomplete = flag;
                        } else {
                            message.gemini_stats_aggregate = flag;
                        }
                    }
                    restored.push(entry);
                }
                ShardReadStatus::Loaded(restored)
            }
            Err(error) => ShardReadStatus::Invalid(error.to_string()),
        };
    }

    if envelope.format_version == MICODE_CACHE_FORMAT_VERSION
        && identity.namespace == ClientId::MiMoCode.as_str()
    {
        type MiMoWireEntry = (
            CachedSourceEntry,
            Option<Vec<crate::sessions::micode::MiMoRowMetadata>>,
        );
        return match bincode::options()
            .with_limit(max_shard_bytes)
            .deserialize::<Vec<MiMoWireEntry>>(envelope.payload)
        {
            Ok(entries) => ShardReadStatus::Loaded(
                entries
                    .into_iter()
                    .map(|(mut entry, metadata)| {
                        entry.micode_metadata = metadata;
                        if !entry.has_valid_micode_metadata() {
                            // Keep the messages available for diagnostics, but force
                            // the MiMo loader to rebuild the entire matched pair.
                            entry.micode_metadata = None;
                        }
                        entry
                    })
                    .collect(),
            ),
            Err(error) => ShardReadStatus::Invalid(error.to_string()),
        };
    }

    if envelope.format_version == CLAUDE_CACHE_FORMAT_VERSION {
        if identity.namespace != ClientId::Claude.as_str() {
            return ShardReadStatus::Stale;
        }
        type ClaudeWireEntry = (
            CachedSourceEntry,
            Option<crate::sessions::claudecode::ClaudeCheckpoint>,
            Vec<crate::sessions::ClaudeEntryUuid>,
        );
        return match bincode::options()
            .with_limit(max_shard_bytes)
            .deserialize::<Vec<ClaudeWireEntry>>(envelope.payload)
        {
            Ok(entries) => {
                let mut restored = Vec::with_capacity(entries.len());
                for (mut entry, checkpoint, entry_uuids) in entries {
                    if entry.messages.len() != entry_uuids.len() {
                        return ShardReadStatus::Invalid(
                            "Claude entry uuid length mismatch".into(),
                        );
                    }
                    for (message, entry_uuid) in entry.messages.iter_mut().zip(entry_uuids) {
                        message.claude_entry_uuid = entry_uuid;
                    }
                    let checkpoint =
                        checkpoint.filter(|checkpoint| checkpoint.has_valid_integrity());
                    restored.push(entry.with_claude_checkpoint(checkpoint));
                }
                ShardReadStatus::Loaded(restored)
            }
            Err(error) => ShardReadStatus::Invalid(error.to_string()),
        };
    }

    if envelope.format_version == LEGACY_CLAUDE_CACHE_FORMAT_VERSION_V13
        && identity.namespace == ClientId::Claude.as_str()
    {
        // Same entries and checkpoints as v14, without entry uuids. Loaded,
        // not migrated: nothing about the rows is stale, and a rebuild would
        // drop history the transcripts no longer hold.
        type ClaudeWireEntryV13 = (
            CachedSourceEntry,
            Option<crate::sessions::claudecode::ClaudeCheckpoint>,
        );
        return match bincode::options()
            .with_limit(max_shard_bytes)
            .deserialize::<Vec<ClaudeWireEntryV13>>(envelope.payload)
        {
            Ok(entries) => ShardReadStatus::Loaded(
                entries
                    .into_iter()
                    .map(|(entry, checkpoint)| {
                        let checkpoint =
                            checkpoint.filter(|checkpoint| checkpoint.has_valid_integrity());
                        entry.with_claude_checkpoint(checkpoint)
                    })
                    .collect(),
            ),
            Err(error) => ShardReadStatus::Invalid(error.to_string()),
        };
    }

    if envelope.format_version == LEGACY_CLAUDE_CACHE_FORMAT_VERSION_V12
        && identity.namespace == ClientId::Claude.as_str()
    {
        type LegacyClaudeWireEntryV12 = (
            LegacyCachedSourceEntryV10,
            Option<LegacyClaudeCheckpointV12>,
        );
        return match bincode::options()
            .with_limit(max_shard_bytes)
            .deserialize::<Vec<LegacyClaudeWireEntryV12>>(envelope.payload)
        {
            Ok(entries) => ShardReadStatus::Migrated(
                entries
                    .into_iter()
                    .map(|(entry, _)| {
                        // The old message digest lacks billing fields, and the old
                        // parser state has no billing-conflict memory. Keep every
                        // retained row but rebuild the checkpoint during backfill.
                        CachedSourceEntry::from(entry)
                    })
                    .collect(),
            ),
            Err(error) => ShardReadStatus::Invalid(error.to_string()),
        };
    }

    if envelope.format_version == LEGACY_MICODE_CACHE_FORMAT_VERSION_V11
        && identity.namespace == ClientId::MiMoCode.as_str()
    {
        type LegacyMiMoWireEntryV11 = (
            LegacyCachedSourceEntryV10,
            Option<Vec<crate::sessions::micode::MiMoRowMetadata>>,
        );
        return match bincode::options()
            .with_limit(max_shard_bytes)
            .deserialize::<Vec<LegacyMiMoWireEntryV11>>(envelope.payload)
        {
            Ok(entries) => ShardReadStatus::Migrated(
                entries
                    .into_iter()
                    .map(|(legacy_entry, metadata)| {
                        let mut entry = CachedSourceEntry::from(legacy_entry);
                        entry.micode_metadata = metadata;
                        if !entry.has_valid_micode_metadata() {
                            // Keep messages available but make the MiMo loader
                            // rebuild an invalid or absent provenance pair.
                            entry.micode_metadata = None;
                        }
                        entry
                    })
                    .collect(),
            ),
            Err(error) => ShardReadStatus::Invalid(error.to_string()),
        };
    }

    if envelope.format_version == LEGACY_MICODE_CACHE_FORMAT_VERSION_V10
        && identity.namespace == ClientId::MiMoCode.as_str()
    {
        type LegacyMiMoWireEntryV10 = (
            LegacyCachedSourceEntryV9,
            Option<Vec<crate::sessions::micode::MiMoRowMetadata>>,
        );
        return match bincode::options()
            .with_limit(max_shard_bytes)
            .deserialize::<Vec<LegacyMiMoWireEntryV10>>(envelope.payload)
        {
            Ok(entries) => migrated_shard(
                entries
                    .into_iter()
                    .map(|(legacy_entry, metadata)| {
                        let mut entry = CachedSourceEntry::from(legacy_entry);
                        entry.micode_metadata = metadata;
                        if !entry.has_valid_micode_metadata() {
                            // Keep messages available but make the MiMo loader
                            // rebuild an invalid or absent provenance pair.
                            entry.micode_metadata = None;
                        }
                        entry
                    })
                    .collect(),
            ),
            Err(error) => ShardReadStatus::Invalid(error.to_string()),
        };
    }

    if envelope.format_version == LEGACY_MICODE_CACHE_FORMAT_VERSION_V9
        && identity.namespace == ClientId::MiMoCode.as_str()
    {
        type LegacyMiMoWireEntryV9 = (
            LegacyCachedSourceEntryV8,
            Option<Vec<crate::sessions::micode::MiMoRowMetadata>>,
        );
        return match bincode::options()
            .with_limit(max_shard_bytes)
            .deserialize::<Vec<LegacyMiMoWireEntryV9>>(envelope.payload)
        {
            Ok(entries) => migrated_shard(
                entries
                    .into_iter()
                    .map(|(legacy_entry, metadata)| {
                        let mut entry = CachedSourceEntry::from(legacy_entry);
                        entry.micode_metadata = metadata;
                        if !entry.has_valid_micode_metadata() {
                            // Keep messages available but make the MiMo loader
                            // rebuild an invalid or absent provenance pair.
                            entry.micode_metadata = None;
                        }
                        entry
                    })
                    .collect(),
            ),
            Err(error) => ShardReadStatus::Invalid(error.to_string()),
        };
    }

    // MiMo's released envelope, whose nested entry is the version-7 layout:
    // it predates `service_tier`, `cache_write_1h`, and `parent_session_id`.
    // Only MiMo can hold one, and MiMo's parser version rides the `opencode
    // schema` family rather than the Pi one, so the messages migrate like any
    // other legacy shard instead of being reported as corruption. The
    // provenance stored beside the entry survives, which is what the envelope
    // exists to keep.
    if envelope.format_version == LEGACY_MICODE_CACHE_FORMAT_VERSION_V8
        && identity.namespace == ClientId::MiMoCode.as_str()
    {
        type LegacyMiMoWireEntry = (
            LegacyCachedSourceEntryV7,
            Option<Vec<crate::sessions::micode::MiMoRowMetadata>>,
        );
        return match bincode::options()
            .with_limit(max_shard_bytes)
            .deserialize::<Vec<LegacyMiMoWireEntry>>(envelope.payload)
        {
            Ok(entries) => migrated_shard(
                entries
                    .into_iter()
                    .map(|(legacy_entry, metadata)| {
                        let mut entry = CachedSourceEntry::from(legacy_entry);
                        entry.micode_metadata = metadata;
                        if !entry.has_valid_micode_metadata() {
                            // Keep messages available but make the MiMo loader
                            // rebuild an invalid or absent provenance pair.
                            entry.micode_metadata = None;
                        }
                        entry
                    })
                    .collect(),
            ),
            Err(error) => ShardReadStatus::Invalid(error.to_string()),
        };
    }

    match envelope.format_version {
        LEGACY_CACHE_FORMAT_VERSION_V4 => {
            migrate_legacy_shard::<LegacyCachedSourceEntryV4>(envelope.payload, max_shard_bytes)
        }
        LEGACY_CACHE_FORMAT_VERSION_V5 => {
            migrate_legacy_shard::<LegacyCachedSourceEntryV5>(envelope.payload, max_shard_bytes)
        }
        LEGACY_CACHE_FORMAT_VERSION_V6 => {
            migrate_legacy_shard::<LegacyCachedSourceEntryV6>(envelope.payload, max_shard_bytes)
        }
        LEGACY_CACHE_FORMAT_VERSION_V7 => {
            migrate_legacy_shard::<LegacyCachedSourceEntryV7>(envelope.payload, max_shard_bytes)
        }
        LEGACY_CACHE_FORMAT_VERSION_V8 => {
            migrate_legacy_shard::<LegacyCachedSourceEntryV8>(envelope.payload, max_shard_bytes)
        }
        // Version 9 already carries `cache_write_1h`, so unlike the older
        // formats it keeps the Claude retention provenance marker: the
        // entry's token split is complete and a reparse would only churn the
        // retained set. It therefore does not go through `migrated_shard`.
        LEGACY_CACHE_FORMAT_VERSION_V9 => {
            match bincode::options()
                .with_limit(max_shard_bytes)
                .deserialize::<Vec<LegacyCachedSourceEntryV9>>(envelope.payload)
            {
                Ok(entries) => ShardReadStatus::Migrated(
                    entries.into_iter().map(CachedSourceEntry::from).collect(),
                ),
                Err(error) => ShardReadStatus::Invalid(error.to_string()),
            }
        }
        LEGACY_CACHE_FORMAT_VERSION_V10 => {
            // Main's parser 18 added pending and settled response records to
            // the positional state, and the parser 19 attribution bump kept
            // that state layout byte-identical (the upstream-produced parser-19
            // fixture pins every persisted state field). It must not be decoded
            // as parser 15. The current type is safe only under this exact
            // version guard; the envelope gate above already rejected every
            // other parser version as stale.
            if identity.namespace == ClientId::Codex.as_str() {
                match identity.parser_version {
                    19 => read_legacy_v10::<LegacyCodexIncrementalV19>(
                        envelope.payload,
                        max_shard_bytes,
                    ),
                    15 => read_legacy_v10::<LegacyCodexIncrementalV15>(
                        envelope.payload,
                        max_shard_bytes,
                    ),
                    _ => ShardReadStatus::Stale,
                }
            } else {
                read_legacy_v10::<LegacyCodexIncrementalV15>(envelope.payload, max_shard_bytes)
            }
        }
        CACHE_FORMAT_VERSION => match bincode::options()
            .with_limit(max_shard_bytes)
            .deserialize(envelope.payload)
        {
            Ok(entries) => ShardReadStatus::Loaded(entries),
            Err(error) => ShardReadStatus::Invalid(error.to_string()),
        },
        _ => ShardReadStatus::Stale,
    }
}

// Version 10 already has complete retention provenance; unlike v4-v8, only
// billing identity needs migration. Do not clear its Claude retention marker.
fn read_legacy_v10<C>(payload: &[u8], max_shard_bytes: u64) -> ShardReadStatus
where
    C: serde::de::DeserializeOwned + Into<CodexIncrementalCache>,
{
    match bincode::options()
        .with_limit(max_shard_bytes)
        .deserialize::<Vec<LegacyCachedSourceEntryV10<C>>>(payload)
    {
        Ok(entries) => {
            ShardReadStatus::Migrated(entries.into_iter().map(CachedSourceEntry::from).collect())
        }
        Err(error) => ShardReadStatus::Invalid(error.to_string()),
    }
}

/// Decode a pre-`cache_write_1h` shard into its exact legacy wire type and
/// convert every entry to the current layout. Shared by the v4-v8 migration
/// arms: each legacy entry type only differs in the fields it carries beside
/// `messages`, and all of them go through [`migrated_shard`] so a Claude entry
/// drops retention provenance it can no longer vouch for.
fn migrate_legacy_shard<T>(payload: &[u8], max_shard_bytes: u64) -> ShardReadStatus
where
    T: serde::de::DeserializeOwned + Into<CachedSourceEntry>,
{
    match bincode::options()
        .with_limit(max_shard_bytes)
        .deserialize::<Vec<T>>(payload)
    {
        Ok(entries) => migrated_shard(entries.into_iter().map(Into::into).collect()),
        Err(error) => ShardReadStatus::Invalid(error.to_string()),
    }
}

fn write_shard_with_limit(
    final_path: &Path,
    identity: CacheIdentity,
    entries: &[CachedSourceEntry],
    max_shard_bytes: u64,
) -> std::io::Result<()> {
    let is_droid = identity.namespace == ClientId::Droid.as_str() && identity.parser_version >= 11;
    let is_micode = identity.namespace == ClientId::MiMoCode.as_str();
    let is_copilot = identity.namespace == ClientId::Copilot.as_str();
    let is_claude = identity.namespace == ClientId::Claude.as_str();
    let is_gemini = identity.namespace == ClientId::Gemini.as_str();
    let is_hindsight = identity.namespace == ClientId::Hindsight.as_str();
    let is_codex = identity.namespace == ClientId::Codex.as_str() && identity.parser_version >= 21;
    let is_grok = identity.namespace == ClientId::Grok.as_str() && identity.parser_version >= 12;
    let payload = if is_grok {
        let entries: Vec<_> = entries
            .iter()
            .map(|entry| {
                let updated_at = entry
                    .messages
                    .first()
                    .and_then(|m| m.grok_snapshot_updated_at);
                (entry, updated_at)
            })
            .collect();
        bincode::options()
            .with_limit(max_shard_bytes)
            .serialize(&entries)
    } else if is_codex {
        let entries: Vec<_> = entries
            .iter()
            .map(|entry| {
                let ids: Vec<_> = entry
                    .messages
                    .iter()
                    .map(|message| message.codex_response_id.as_deref())
                    .collect();
                (entry, ids)
            })
            .collect();
        bincode::options()
            .with_limit(max_shard_bytes)
            .serialize(&entries)
    } else if is_droid {
        let entries: Vec<_> = entries
            .iter()
            .map(|entry| (entry, entry.droid_checkpoint))
            .collect();
        bincode::options()
            .with_limit(max_shard_bytes)
            .serialize(&entries)
    } else if is_copilot {
        let entries: Vec<_> = entries
            .iter()
            .map(|entry| {
                let contexts: Vec<_> = entry
                    .messages
                    .iter()
                    .map(|message| {
                        (
                            message.copilot_context,
                            message.cache_hit_rate_incomplete,
                            message.copilot_request.as_ref(),
                        )
                    })
                    .collect();
                (entry, contexts)
            })
            .collect();
        bincode::options()
            .with_limit(max_shard_bytes)
            .serialize(&entries)
    } else if is_micode {
        let entries: Vec<_> = entries
            .iter()
            .map(|entry| (entry, &entry.micode_metadata))
            .collect();
        bincode::options()
            .with_limit(max_shard_bytes)
            .serialize(&entries)
    } else if is_claude {
        let entries: Vec<_> = entries
            .iter()
            .map(|entry| {
                let entry_uuids: Vec<_> = entry
                    .messages
                    .iter()
                    .map(|message| message.claude_entry_uuid)
                    .collect();
                (entry, &entry.claude_checkpoint, entry_uuids)
            })
            .collect();
        bincode::options()
            .with_limit(max_shard_bytes)
            .serialize(&entries)
    } else if is_gemini || is_hindsight {
        let entries: Vec<_> = entries
            .iter()
            .map(|entry| {
                let flags: Vec<_> = entry
                    .messages
                    .iter()
                    .map(|message| {
                        if is_hindsight {
                            message.cache_hit_rate_incomplete
                        } else {
                            message.gemini_stats_aggregate
                        }
                    })
                    .collect();
                (entry, flags)
            })
            .collect();
        bincode::options()
            .with_limit(max_shard_bytes)
            .serialize(&entries)
    } else {
        bincode::options()
            .with_limit(max_shard_bytes)
            .serialize(entries)
    }
    .map_err(std::io::Error::other)?;
    let envelope = CachedShardEnvelope {
        format_version: if is_grok {
            GROK_CACHE_FORMAT_VERSION
        } else if is_codex {
            CODEX_CACHE_FORMAT_VERSION
        } else if is_droid {
            DROID_CACHE_FORMAT_VERSION
        } else if is_copilot {
            COPILOT_CACHE_FORMAT_VERSION
        } else if is_micode {
            MICODE_CACHE_FORMAT_VERSION
        } else if is_claude {
            CLAUDE_CACHE_FORMAT_VERSION
        } else if is_gemini {
            GEMINI_CACHE_FORMAT_VERSION
        } else if is_hindsight {
            HINDSIGHT_CACHE_FORMAT_VERSION
        } else {
            CACHE_FORMAT_VERSION
        },
        parser_namespace: identity.namespace.to_string(),
        parser_version: identity.parser_version,
        payload,
    };
    let parent = final_path
        .parent()
        .ok_or_else(|| std::io::Error::other("cache shard has no parent directory"))?;
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_nanos() as u64)
        .unwrap_or(0);
    let tmp_path = parent.join(format!(
        ".{}.{}.{nanos:x}.tmp",
        final_path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("source-message-cache"),
        std::process::id(),
    ));

    // INVARIANT: shard writes use atomic temp-file replacement. Never remove
    // the canonical shard before the replacement is completely serialized and
    // fsynced, or one failed large shard write could destroy its last good copy.
    let write_result = (|| -> std::io::Result<()> {
        #[cfg(test)]
        abort_source_cache_save_at("before-temp");
        let file = File::create(&tmp_path)?;
        let mut writer = BufWriter::new(file);
        bincode::options()
            .with_limit(max_shard_bytes)
            .serialize_into(&mut writer, &envelope)
            .map_err(std::io::Error::other)?;
        writer.flush()?;
        writer.get_ref().sync_all()?;
        drop(writer);
        #[cfg(test)]
        abort_source_cache_save_at("after-temp-sync");
        crate::fs_atomic::replace_file(&tmp_path, final_path)?;
        #[cfg(test)]
        abort_source_cache_save_at("after-rename");
        let final_file = OpenOptions::new().read(true).write(true).open(final_path)?;
        final_file.sync_all()?;
        Ok(())
    })();

    if write_result.is_err() {
        let _ = fs::remove_file(&tmp_path);
    }
    write_result
}

fn read_sample_hash(file: &mut File, offset: u64, len: usize) -> Option<FileSampleHash> {
    if len == 0 {
        return Some(FileSampleHash {
            offset,
            len: 0,
            hash: 0,
        });
    }

    file.seek(SeekFrom::Start(offset)).ok()?;
    let mut buffer = vec![0_u8; len];
    file.read_exact(&mut buffer).ok()?;

    Some(FileSampleHash {
        offset,
        len: len as u64,
        hash: hash_bytes(&buffer),
    })
}

fn compute_sample_hashes(path: &Path, size: u64) -> Option<Vec<FileSampleHash>> {
    if path.metadata().ok()?.is_dir() {
        return Some(Vec::new());
    }
    if size == 0 {
        return Some(Vec::new());
    }

    let mut file = File::open(path).ok()?;
    let offsets = sample_offsets(size);
    offsets
        .into_iter()
        .map(|(offset, len)| read_sample_hash(&mut file, offset, len))
        .collect()
}

fn sample_offsets(size: u64) -> Vec<(u64, usize)> {
    let sample_len = size.min(FINGERPRINT_SAMPLE_BYTES as u64) as usize;
    if sample_len == 0 {
        return Vec::new();
    }

    let max_offset = size.saturating_sub(sample_len as u64);
    let mut offsets = if max_offset == 0 {
        vec![0]
    } else {
        vec![
            0,
            max_offset / 4,
            max_offset / 2,
            max_offset.saturating_mul(3) / 4,
            max_offset,
        ]
    };
    offsets.sort_unstable();
    offsets.dedup();
    offsets.truncate(FINGERPRINT_SAMPLE_POINTS);
    offsets
        .into_iter()
        .map(|offset| (offset, sample_len))
        .collect()
}

fn hash_bytes(bytes: &[u8]) -> u64 {
    let mut hash = 0xcbf29ce484222325_u64;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

/// Whether a fingerprint carries a whole-file `content_hash`.
///
/// Most warm validation uses size + mtime + samples
/// ([`primary_fingerprint_matches`] and [`related_fingerprint_metadata_matches`]).
/// Codex reads `content_hash` for incremental resume, while Prime and Devin
/// CLI session logs hash the complete bytes on every warm hit because their
/// cached messages and reconciliation/recount accounting must describe one
/// exact byte snapshot. Generic parsers and SQLite sources store a zero
/// sentinel so their changed or cold files do not pay for a whole-file hash
/// that cannot affect parsing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ContentHashMode {
    Full,
    SamplesOnly,
}

fn file_fingerprint_parts(
    path: &Path,
    mode: ContentHashMode,
) -> Option<(u64, u64, Vec<FileSampleHash>, [u8; 32])> {
    let metadata = path.metadata().ok()?;
    let size = metadata.len();
    let modified_ns = metadata
        .modified()
        .ok()?
        .duration_since(UNIX_EPOCH)
        .ok()?
        .as_nanos() as u64;
    let sample_hashes = compute_sample_hashes(path, size)?;
    let content_hash = if metadata.is_dir() {
        [0_u8; 32]
    } else {
        match mode {
            ContentHashMode::Full => hash_prefix(path, size)?,
            ContentHashMode::SamplesOnly => [0_u8; 32],
        }
    };
    Some((size, modified_ns, sample_hashes, content_hash))
}

fn append_path_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut os = OsString::from(path.as_os_str());
    os.push(suffix);
    PathBuf::from(os)
}

fn hash_prefix(path: &Path, len: u64) -> Option<[u8; 32]> {
    #[cfg(test)]
    FULL_HASH_CALLS.with(|calls| calls.set(calls.get() + 1));

    let mut file = File::open(path).ok()?;
    let mut hasher = Sha256::new();
    hash_next(&mut file, &mut hasher, len)?;
    Some(hasher.finalize().into())
}

fn hash_next(file: &mut File, hasher: &mut Sha256, mut remaining: u64) -> Option<()> {
    let mut buffer = [0_u8; HASH_BUFFER_BYTES];

    while remaining > 0 {
        let bytes_to_read = remaining.min(HASH_BUFFER_BYTES as u64) as usize;
        let read = file.read(&mut buffer[..bytes_to_read]).ok()?;
        if read == 0 {
            return None;
        }
        hasher.update(&buffer[..read]);
        remaining -= read as u64;
    }

    Some(())
}

#[cfg(test)]
fn full_hash_call_count() -> usize {
    FULL_HASH_CALLS.with(std::cell::Cell::get)
}

#[cfg(test)]
pub(crate) fn build_codex_incremental_cache(
    path: &Path,
    consumed_offset: u64,
    state: CodexParseState,
) -> Option<CodexIncrementalCache> {
    let ends_with_newline = consumed_offset == 0 || file_ends_with_newline(path, consumed_offset);
    if !ends_with_newline {
        return None;
    }

    Some(CodexIncrementalCache {
        state,
        consumed_offset,
        ends_with_newline,
        prefix_hash: hash_prefix(path, consumed_offset)?,
    })
}

/// Build Codex incremental state when the caller already hashed the complete
/// consumed prefix. Full-file Codex fingerprints are also the prefix hash when
/// `consumed_offset` equals the current file size, so accepting that digest
/// avoids a second read of the transcript.
pub(crate) fn build_codex_incremental_cache_with_prefix_hash(
    path: &Path,
    consumed_offset: u64,
    state: CodexParseState,
    prefix_hash: [u8; 32],
) -> Option<CodexIncrementalCache> {
    let ends_with_newline = consumed_offset == 0 || file_ends_with_newline(path, consumed_offset);
    if !ends_with_newline {
        return None;
    }

    Some(CodexIncrementalCache {
        state,
        consumed_offset,
        ends_with_newline,
        prefix_hash,
    })
}

fn file_ends_with_newline(path: &Path, size: u64) -> bool {
    if size == 0 {
        return true;
    }

    let mut file = match File::open(path) {
        Ok(file) => file,
        Err(_) => return false,
    };
    if file.seek(SeekFrom::Start(size.saturating_sub(1))).is_err() {
        return false;
    }

    let mut byte = [0_u8; 1];
    file.read_exact(&mut byte).is_ok() && byte[0] == b'\n'
}

/// Verify every byte before the checkpoint, including unsampled regions.
/// Continue the same SHA-256 stream over the suffix for the next checkpoint.
pub(crate) fn codex_append_fingerprint(
    path: &Path,
    cached: &CodexIncrementalCache,
    mut current: SourceFingerprint,
) -> Option<SourceFingerprint> {
    if !cached.ends_with_newline || current.size <= cached.consumed_offset {
        return None;
    }
    let mut file = File::open(path).ok()?;
    let mut hasher = Sha256::new();
    hash_next(&mut file, &mut hasher, cached.consumed_offset)?;
    if hasher.clone().finalize()[..] != cached.prefix_hash {
        return None;
    }
    hash_next(
        &mut file,
        &mut hasher,
        current.size - cached.consumed_offset,
    )?;
    current.content_hash = hasher.finalize().into();
    Some(current)
}

pub(crate) fn codex_snapshot_matches(path: &Path, fingerprint: &SourceFingerprint) -> bool {
    metadata_signature(path).ok() == Some((fingerprint.size, fingerprint.modified_ns))
}

pub(crate) fn codex_cache_entry_matches_fingerprint(
    cached: &CachedSourceEntry,
    fingerprint: &SourceFingerprint,
) -> bool {
    let Some(codex_incremental) = cached.codex_incremental.as_ref() else {
        return false;
    };

    codex_incremental.consumed_offset == fingerprint.size
        && codex_incremental.ends_with_newline
        && codex_incremental.prefix_hash == fingerprint.content_hash
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paths::json_path_literal;
    use crate::TokenBreakdown;
    use std::io::Write;
    use tempfile::{NamedTempFile, TempDir};

    #[test]
    fn released_codex_v10_parser15_migrates_incremental_ordinal_and_warm_roundtrips() {
        // Exercise the frozen historical decoder independently of the current
        // parser identity, which correctly rejects this shard as stale.
        let identity = CacheIdentity {
            namespace: ClientId::Codex.as_str(),
            parser_version: 15,
        };
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("legacy.bin");
        let bytes =
            include_bytes!("../tests/fixtures/billing-cache/codex-v10-parser15.bin").to_vec();
        std::fs::write(&path, &bytes).unwrap();
        let ShardReadStatus::Migrated(entries) = read_shard(&path, identity) else {
            panic!("released parser-15 v10 cache must migrate");
        };
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
        let cached = entries[0].codex_incremental.as_ref().unwrap();
        assert_eq!(cached.state.usage_event_ordinal, 129);
        assert_eq!(cached.state.session_provider.as_deref(), Some("gateway"));
        assert!(cached.state.pending_turn_start);
        assert!(cached.state.turn_coverage.turn_ids.contains("turn-1"));
        assert!(cached.state.turn_coverage.without_turn_id);
        assert_eq!(cached.consumed_offset, 3);
        assert_eq!(entries[0].messages[0].session_id, "released-codex");
        write_shard_with_limit(&path, identity, &entries, MAX_CACHE_SHARD_BYTES).unwrap();
        let ShardReadStatus::Loaded(warm) = read_shard(&path, identity) else {
            panic!("rewritten cache must load warm");
        };
        assert_eq!(
            warm[0]
                .codex_incremental
                .as_ref()
                .unwrap()
                .state
                .usage_event_ordinal,
            129
        );
    }

    #[test]
    fn released_codex_v10_parser19_preserves_state_and_resumes_without_double_counting() {
        use crate::sessions::codex::parse_codex_file_incremental;
        let identity = CacheIdentity {
            namespace: ClientId::Codex.as_str(),
            parser_version: 19,
        };
        assert_eq!(identity.parser_version, 19);
        let dir = TempDir::new().unwrap();
        let shard = dir.path().join("legacy.bin");
        let source = dir.path().join("codex-v10-parser19.jsonl");
        // Produced by the unmodified upstream writer at `aed9e7e1` (parser 19)
        // from the same transcript inputs and with byte-identical incremental
        // state as the parser-18 producer set in `codex-parser18/`.
        let bytes = include_bytes!("../tests/fixtures/billing-cache/codex-v10-parser19.bin");
        let prefix = include_str!("../tests/fixtures/billing-cache/codex-parser18/prefix.jsonl");
        let append_pending =
            include_str!("../tests/fixtures/billing-cache/codex-parser18/append-pending.jsonl");
        let append_settled =
            include_str!("../tests/fixtures/billing-cache/codex-parser18/append-settled.jsonl");
        let expected: serde_json::Value = serde_json::from_str(include_str!(
            "../tests/fixtures/billing-cache/codex-parser18/expected-prefix-state.json"
        ))
        .unwrap();
        std::fs::write(&shard, bytes).unwrap();
        std::fs::write(&source, prefix).unwrap();
        let ShardReadStatus::Migrated(entries) = read_shard(&shard, identity) else {
            panic!("upstream parser-19 v10 state must migrate without positional corruption");
        };
        assert_eq!(std::fs::read(&shard).unwrap(), bytes);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].billing_identity_generation, 0);
        assert_eq!(entries[0].messages.len(), 2);
        assert!(entries[0]
            .messages
            .iter()
            .all(|m| m.billing_identity.id().is_none()));
        let fixture_timezone = crate::bucket_tz::BucketTimezone::Pinned(chrono_tz::UTC);
        assert!(entries[0]
            .messages
            .iter()
            .all(|message| message.date == "2026-10-01"));
        let cached = entries[0].codex_incremental.as_ref().unwrap();
        assert_eq!(
            serde_json::to_value(LegacyCodexIncrementalV19::from(cached.clone())).unwrap(),
            expected
        );
        assert!(!cached.state.has_entered_review_mode);
        assert!(cached.state.has_own_turn_context);
        assert_eq!(cached.consumed_offset, prefix.len() as u64);
        assert_eq!(cached.state.usage_event_ordinal, 1);
        assert!(cached.state.pending_usage_record.is_some());
        assert_eq!(cached.state.settled_usage_records.len(), 1);
        assert_eq!(
            hash_prefix(&source, cached.consumed_offset),
            Some(cached.prefix_hash)
        );

        write_shard_with_limit(&shard, identity, &entries, MAX_CACHE_SHARD_BYTES).unwrap();
        let ShardReadStatus::Loaded(mut warm) = read_shard(&shard, identity) else {
            panic!("migrated state must survive a current-format warm reload");
        };
        assert_eq!(warm[0].messages, entries[0].messages);
        let entry = warm.remove(0);
        assert_eq!(entry.billing_identity_generation, 0);
        let cached = entry.codex_incremental.unwrap();
        assert_eq!(
            serde_json::to_value(LegacyCodexIncrementalV19::from(cached.clone())).unwrap(),
            expected
        );
        assert!(!cached.state.has_entered_review_mode);
        assert!(cached.state.has_own_turn_context);
        std::fs::OpenOptions::new()
            .append(true)
            .open(&source)
            .unwrap()
            .write_all(append_pending.as_bytes())
            .unwrap();
        let pending = parse_codex_file_incremental(&source, cached.consumed_offset, cached.state);
        assert!(pending.parse_succeeded);
        assert_eq!(pending.messages.len(), 1);
        assert_eq!(pending.messages[0].tokens.total(), 330);
        assert_eq!(
            pending.messages[0].codex_response_id.as_deref(),
            Some("response-pending")
        );
        assert_eq!(pending.messages[0].billing_identity.id(), Some("gateway"));
        assert_eq!(
            pending.messages[0].service_tier.as_deref(),
            Some("priority")
        );
        assert!(pending.messages[0].is_turn_start);
        assert!(pending.state.pending_usage_record.is_none());
        assert_eq!(pending.state.settled_usage_records.len(), 1);
        std::fs::OpenOptions::new()
            .append(true)
            .open(&source)
            .unwrap()
            .write_all(append_settled.as_bytes())
            .unwrap();
        let settled = parse_codex_file_incremental(&source, pending.consumed_offset, pending.state);
        assert!(settled.parse_succeeded);
        assert!(
            settled.messages.is_empty(),
            "late token_count must not count a settled record twice"
        );
        assert!(settled.state.settled_usage_records.is_empty());
        assert!(settled.state.pending_usage_record.is_none());
        let fresh = parse_codex_file_incremental(&source, 0, CodexParseState::default());
        assert!(fresh.parse_succeeded);
        let mut resumed = entry.messages;
        resumed.extend(pending.messages);
        assert_eq!(resumed.len(), 3);
        assert_eq!(resumed.len(), fresh.messages.len());
        assert_eq!(resumed.iter().map(|m| m.tokens.total()).sum::<i64>(), 660);
        // Historical rows intentionally have no inferred billing identity; a
        // complete identity backfill is a separate cache-loader operation.
        // The frozen producer ran in UTC; newly parsed display dates follow
        // the host timezone. Compare copies in one zone without changing the
        // historical payload or the process-global timezone.
        for (mut actual, mut fresh) in resumed.into_iter().zip(fresh.messages) {
            actual.rebucket_date(&fixture_timezone);
            fresh.rebucket_date(&fixture_timezone);
            fresh.billing_identity = actual.billing_identity.clone();
            assert_eq!(actual, fresh);
        }
        assert_eq!(fresh.state.turn_coverage, settled.state.turn_coverage);
        let mut fresh_state = serde_json::to_value(&fresh.state).unwrap();
        let mut resumed_state = serde_json::to_value(&settled.state).unwrap();
        fresh_state.as_object_mut().unwrap().remove("turn_coverage");
        resumed_state
            .as_object_mut()
            .unwrap()
            .remove("turn_coverage");
        assert_eq!(fresh_state, resumed_state);
    }

    #[test]
    #[serial_test::serial]
    fn released_claude_v12_preserves_history_and_rebuilds_billing_checkpoint() {
        let dir = TempDir::new().unwrap();
        let _env = sandbox_cache_env(dir.path());
        let identity = CacheIdentity::for_client(ClientId::Claude);
        assert_eq!(identity.parser_version, 2);
        let bytes = include_bytes!("../tests/fixtures/billing-cache/claude-v12-parser2.bin");
        let shard = dir.path().join("legacy.bin");
        std::fs::write(&shard, bytes).unwrap();
        let ShardReadStatus::Migrated(mut entries) = read_shard(&shard, identity) else {
            panic!("released Claude-v12 history must migrate independently of MiMo-v12");
        };
        assert_eq!(std::fs::read(&shard).unwrap(), bytes);
        assert_eq!(entries.len(), 1);
        let entry = &entries[0];
        assert_eq!(entry.billing_identity_generation, 0);
        assert!(entry.claude_checkpoint.is_none());
        assert!(entry
            .messages
            .iter()
            .all(|message| message.billing_identity.id().is_none()));
        assert_eq!(
            entry.retained_message_keys(),
            HashSet::from(["msg_retained:req_retained".to_string()])
        );
        // Compare the entire historical entry, not only a conveniently empty
        // checkpoint. Every token bucket, linkage and provenance index matters.
        let expected: serde_json::Value = serde_json::from_str(include_str!(
            "../tests/fixtures/billing-cache/claude-parser2/expected-entry.json"
        ))
        .unwrap();
        let mut actual = serde_json::to_value(entry).unwrap();
        actual
            .as_object_mut()
            .unwrap()
            .remove("billing_identity_generation");
        for message in actual["messages"].as_array_mut().unwrap() {
            for field in ["billing_identity", "pricing_model_id", "estimate_status"] {
                message.as_object_mut().unwrap().remove(field);
            }
        }
        assert_eq!(actual, expected);
        write_shard_with_limit(&shard, identity, &entries, MAX_CACHE_SHARD_BYTES).unwrap();
        let ShardReadStatus::Loaded(warm) = read_shard(&shard, identity) else {
            panic!("current Claude envelope must preserve migrated history warm");
        };
        assert_eq!(warm[0].messages, entry.messages);
        assert_eq!(
            warm[0].fallback_timestamp_indices,
            entry.fallback_timestamp_indices
        );
        assert_eq!(warm[0].billing_identity_generation, 0);
        assert!(warm[0].claude_checkpoint.is_none());

        let source = dir
            .path()
            .join(".claude/projects/synthetic-project/claude-v12.jsonl");
        std::fs::create_dir_all(source.parent().unwrap()).unwrap();
        let mut entry = entries.remove(0);
        entry.path = CachedPath::from_path(&source);
        let historical = entry.messages.clone();
        let mut cache = SourceMessageCache::load();
        cache.insert(entry);
        cache.save_if_dirty();
        drop(cache);
        let scan = || {
            crate::parse_all_messages_with_pricing_with_env_strategy(
                dir.path().to_str().unwrap(),
                &["claude".to_string()],
                None,
                false,
                &crate::scanner::ScannerSettings {
                    bucket_timezone: Some("UTC".to_string()),
                    ..Default::default()
                },
            )
        };
        let mut missing = scan();
        missing.sort_by(|a, b| a.dedup_key.cmp(&b.dedup_key));
        let mut expected_missing = historical;
        expected_missing.sort_by(|a, b| a.dedup_key.cmp(&b.dedup_key));
        assert_eq!(
            missing, expected_missing,
            "missing live bytes must not erase cached Claude history"
        );
        assert_eq!(
            SourceMessageCache::load()
                .get(identity, &source)
                .unwrap()
                .billing_identity_generation,
            0
        );

        // Restored live bytes rebuild billing even though their old checkpoint
        // could not be reused. The absent historical row must remain unknown.
        std::fs::write(
            &source,
            include_str!("../tests/fixtures/billing-cache/claude-parser2/prefix.jsonl"),
        )
        .unwrap();
        let rebuilt = scan();
        assert_eq!(rebuilt.len(), 3);
        for message in &rebuilt {
            let retained = message.dedup_key.as_deref() == Some("msg_retained:req_retained");
            assert_eq!(
                message.billing_identity.id(),
                if retained { None } else { Some("gateway") }
            );
        }
        let rebuilt_entry = SourceMessageCache::load().get(identity, &source).unwrap();
        assert_eq!(rebuilt_entry.billing_identity_generation, 1);
        assert!(rebuilt_entry.claude_checkpoint.is_some());
        assert_eq!(
            rebuilt_entry.retained_message_keys(),
            HashSet::from(["msg_retained:req_retained".to_string()])
        );
        assert!(!crate::CLAUDE_RESUMED_PATHS
            .lock()
            .unwrap()
            .iter()
            .any(|p| p == &source));
        std::fs::OpenOptions::new()
            .append(true)
            .open(&source)
            .unwrap()
            .write_all(include_bytes!(
                "../tests/fixtures/billing-cache/claude-parser2/append.jsonl"
            ))
            .unwrap();
        let mut resumed = scan();
        assert_eq!(resumed.len(), 4);
        assert!(crate::CLAUDE_RESUMED_PATHS
            .lock()
            .unwrap()
            .iter()
            .any(|p| p == &source));
        let live = resumed
            .iter()
            .find(|m| m.dedup_key.as_deref() == Some("msg_live:req_live"))
            .unwrap();
        assert_eq!(
            (
                live.tokens.cache_write,
                live.tokens.cache_write_1h,
                live.tokens.output
            ),
            (800, 500, 50)
        );
        let expected: serde_json::Value = serde_json::from_str(include_str!(
            "../tests/fixtures/billing-cache/claude-parser2/expected-rebuilt-messages-with-history.json"
        )).unwrap();
        let expected: Vec<UnifiedMessage> = serde_json::from_value(expected).unwrap();
        for message in &mut resumed {
            message.billing_identity = crate::sessions::BillingIdentity::Unknown;
            message.pricing_model_id = None;
            // Not part of the frozen layout (a Claude envelope sidecar).
            message.claude_entry_uuid = Default::default();
        }
        let mut expected = expected;
        expected.sort_by(|a, b| a.dedup_key.cmp(&b.dedup_key));
        resumed.sort_by(|a, b| a.dedup_key.cmp(&b.dedup_key));
        assert_eq!(resumed, expected);
        let mut warm = scan();
        for message in &mut warm {
            message.billing_identity = crate::sessions::BillingIdentity::Unknown;
            message.pricing_model_id = None;
            // Not part of the frozen layout (a Claude envelope sidecar).
            message.claude_entry_uuid = Default::default();
        }
        warm.sort_by(|a, b| a.dedup_key.cmp(&b.dedup_key));
        assert_eq!(
            warm, expected,
            "current checkpoint rewrite must not lose or duplicate history"
        );
    }

    /// The remaining `claude-parser2` provenance files are consumed here: the
    /// producer derived its frozen shard from `prefix + append == complete`,
    /// and `expected-complete-messages.json` is the frozen producer's parse of
    /// the complete transcript. A cold parse of those bytes must still match
    /// it, modulo the billing fields this branch introduced.
    #[test]
    #[serial_test::serial]
    fn claude_parser2_complete_transcript_matches_frozen_producer_output() {
        let dir = TempDir::new().unwrap();
        let _env = sandbox_cache_env(dir.path());
        let prefix = include_str!("../tests/fixtures/billing-cache/claude-parser2/prefix.jsonl");
        let append = include_str!("../tests/fixtures/billing-cache/claude-parser2/append.jsonl");
        let complete =
            include_str!("../tests/fixtures/billing-cache/claude-parser2/complete.jsonl");
        assert_eq!(
            format!("{prefix}{append}"),
            complete,
            "a silent edit to one fixture file would detach the provenance set"
        );
        let source = dir
            .path()
            .join(".claude/projects/synthetic-project/claude-v12.jsonl");
        std::fs::create_dir_all(source.parent().unwrap()).unwrap();
        std::fs::write(&source, complete).unwrap();
        let mut messages = crate::parse_all_messages_with_pricing_with_env_strategy(
            dir.path().to_str().unwrap(),
            &["claude".to_string()],
            None,
            false,
            &crate::scanner::ScannerSettings {
                bucket_timezone: Some("UTC".to_string()),
                ..Default::default()
            },
        );
        let mut expected: Vec<UnifiedMessage> = serde_json::from_str(include_str!(
            "../tests/fixtures/billing-cache/claude-parser2/expected-complete-messages.json"
        ))
        .unwrap();
        // The frozen producer predates billing identity and pricing model
        // preservation; everything else must match exactly.
        for message in &mut messages {
            message.billing_identity = crate::sessions::BillingIdentity::Unknown;
            message.pricing_model_id = None;
            // Not part of the frozen layout (a Claude envelope sidecar).
            message.claude_entry_uuid = Default::default();
        }
        expected.sort_by(|a, b| a.dedup_key.cmp(&b.dedup_key));
        messages.sort_by(|a, b| a.dedup_key.cmp(&b.dedup_key));
        assert_eq!(messages, expected);
    }

    #[test]
    fn historical_codex_cache_is_stale_before_decoding_old_state() {
        let identity = CacheIdentity::for_client(ClientId::Codex);
        assert_eq!(identity.parser_version, 22);
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("old.bin");
        for bytes in [
            include_bytes!("../tests/fixtures/billing-cache/codex-v10-parser14.bin").as_slice(),
            include_bytes!("../tests/fixtures/billing-cache/codex-v10-parser15.bin").as_slice(),
            // Parser 18 predates the OpenCodex combo-attribution bump, so its
            // released shard is rejected by version before any payload decode.
            include_bytes!("../tests/fixtures/billing-cache/codex-v10-parser18.bin").as_slice(),
            // Parser 19 predates the codex review parent rollout exemption, so its
            // released shard is rejected by version before any payload decode.
            include_bytes!("../tests/fixtures/billing-cache/codex-v10-parser19.bin").as_slice(),
        ] {
            std::fs::write(&path, bytes).unwrap();
            assert!(matches!(
                read_shard(&path, identity),
                ShardReadStatus::Stale
            ));
            assert_eq!(std::fs::read(&path).unwrap(), bytes);
        }
    }

    #[test]
    #[serial_test::serial]
    fn cache_warning_is_deferred_once_while_the_tui_is_active() {
        const CONTEXT: &str = "test source cache warning deferral";
        let mut tui = crate::tui_signal::TuiActiveGuard::capture();
        assert!(
            crate::tui_signal::take_deferred_stderr_for_test().is_empty(),
            "the test must not inherit deferred diagnostics"
        );

        // Deliberately the real process-global set, so the production entry
        // point and its once-per-context bookkeeping stay covered. The
        // poisoning test below is the one that needs an isolated set.
        tui.set(true);
        let path = Path::new("cache-warning-test");
        let error = std::io::Error::other("simulated cache failure");
        warn_cache_failure_once(CONTEXT, path, &error);
        warn_cache_failure_once(CONTEXT, path, &error);

        assert_eq!(
            crate::tui_signal::take_deferred_stderr_for_test(),
            vec![format!(
                "tokscale: warning: {CONTEXT} ({}): {error}",
                path.display()
            )],
            "a repeated failure should leave one complete warning for terminal restore"
        );
    }

    #[test]
    #[serial_test::serial]
    fn cache_warning_survives_a_poisoned_once_only_set() {
        const CONTEXT: &str = "test source cache warning after poisoning";
        let mut tui = crate::tui_signal::TuiActiveGuard::capture();
        assert!(
            crate::tui_signal::take_deferred_stderr_for_test().is_empty(),
            "the test must not inherit deferred diagnostics"
        );

        // Poison a set scoped to this test rather than the process-global one:
        // poisoning cannot be undone, so poisoning the real set would make
        // every later test in this binary depend on the recovery under test.
        let warned: Mutex<HashSet<&'static str>> = Mutex::new(HashSet::new());

        // An unrelated panic while the once-only set is locked poisons the
        // mutex. The warning must still reach the user instead of being
        // silently swallowed by the poison.
        //
        // No panic hook is installed here. The hook is process-global, so
        // swapping it would suppress the diagnostics of whatever else runs in
        // parallel; this unwind happens on the test's own thread, which
        // libtest already captures, so the expected panic message is only
        // printed if this test fails.
        let poisoned = std::panic::catch_unwind(|| {
            let _guard = warned.lock().expect("set is not yet poisoned");
            panic!("unrelated panic while holding the once-only set");
        });
        assert!(poisoned.is_err(), "the helper panic must have unwound");
        assert!(
            warned.is_poisoned(),
            "the once-only set must be poisoned for this test to mean anything"
        );

        tui.set(true);
        let path = Path::new("cache-warning-poison-test");
        let error = std::io::Error::other("simulated cache failure");
        warn_cache_failure_once_in(&warned, CONTEXT, path, &error);
        warn_cache_failure_once_in(&warned, CONTEXT, path, &error);

        assert_eq!(
            crate::tui_signal::take_deferred_stderr_for_test(),
            vec![format!(
                "tokscale: warning: {CONTEXT} ({}): {error}",
                path.display()
            )],
            "a poisoned once-only set must still defer exactly one warning"
        );
    }

    #[test]
    fn from_roo_path_invalidates_on_history_only_change() {
        // parse_roo_kilo_file reads model/agent from the sibling
        // api_conversation_history.json, so a history-only rewrite (ui_messages
        // byte-identical) must change the fingerprint or the cache serves stale
        // model/agent/pricing.
        let dir = TempDir::new().unwrap();
        let ui = dir.path().join("ui_messages.json");
        std::fs::write(&ui, b"[]").unwrap();
        let history = dir.path().join("api_conversation_history.json");
        std::fs::write(&history, b"<model>claude-sonnet-4</model>").unwrap();

        let roo_before = SourceFingerprint::from_roo_path(&ui).unwrap();
        let plain_before = SourceFingerprint::from_path(&ui).unwrap();

        // Rewrite the history only; leave ui_messages.json byte-identical.
        std::fs::write(&history, b"<model>claude-opus-4</model>").unwrap();

        let roo_after = SourceFingerprint::from_roo_path(&ui).unwrap();
        let plain_after = SourceFingerprint::from_path(&ui).unwrap();

        assert_ne!(
            roo_before, roo_after,
            "a history-only change must alter the roo fingerprint"
        );
        assert_eq!(
            plain_before, plain_after,
            "from_path ignores the history sibling (control)"
        );
    }

    #[test]
    fn cline_cli_fingerprint_tracks_manifest_changes() {
        let dir = TempDir::new().unwrap();
        let messages = dir.path().join("session.messages.json");
        let manifest = dir.path().join("session.json");
        std::fs::write(&messages, br#"{"messages":[]}"#).unwrap();

        let initial = match SourceFingerprint::check_cline_path_samples_only(&messages, None) {
            Some(FingerprintStatus::Changed(fingerprint)) => fingerprint,
            other => panic!("expected an initial fingerprint, got {other:?}"),
        };
        assert!(initial.related_files.iter().any(|related| {
            related.suffix == "manifest.json"
                && related.path.to_path_buf() == manifest
                && !related.exists
        }));
        assert!(matches!(
            SourceFingerprint::check_cline_path_samples_only(&messages, Some(&initial)),
            Some(FingerprintStatus::Unchanged)
        ));

        std::fs::write(&manifest, br#"{"title":"first"}"#).unwrap();
        assert!(matches!(
            SourceFingerprint::check_cline_path_samples_only(&messages, Some(&initial)),
            Some(FingerprintStatus::Changed(_))
        ));

        let with_manifest =
            match SourceFingerprint::check_cline_path_samples_only(&messages, Some(&initial)) {
                Some(FingerprintStatus::Changed(fingerprint)) => fingerprint,
                other => panic!("expected a refreshed fingerprint, got {other:?}"),
            };
        std::fs::write(&manifest, br#"{"title":"second"}"#).unwrap();
        assert!(matches!(
            SourceFingerprint::check_cline_path_samples_only(&messages, Some(&with_manifest)),
            Some(FingerprintStatus::Changed(_))
        ));
    }

    fn restore_env_var(key: &str, value: Option<impl AsRef<std::ffi::OsStr>>) {
        unsafe {
            match value {
                Some(value) => std::env::set_var(key, value),
                None => std::env::remove_var(key),
            }
        }
    }

    /// Pin every env var the cache resolvers consult so the test stays
    /// inside `temp_home`, until the returned guard drops. CI runners can leak
    /// `XDG_CONFIG_HOME` / `XDG_CACHE_HOME` from the host, which would resolve
    /// cache shards outside the sandbox.
    ///
    /// The restore has to be a `Drop` guard rather than a trailing call. A
    /// failing assertion panics before any trailing restore runs, and of the
    /// variables here `TOKSCALE_CONFIG_DIR` is consulted first on every
    /// platform — so a leaked one aims every later test in this binary at a
    /// `TempDir` that has already been dropped, which is the contamination this
    /// sandbox exists to prevent. `serial_test` prevents overlap, not
    /// inheritance.
    #[must_use = "the sandbox is torn down as soon as the guard drops; bind it to a \
                  named variable that outlives the test body"]
    fn sandbox_cache_env(temp_home: &std::path::Path) -> crate::paths::test_env::EnvGuard {
        let mut env = crate::paths::test_env::EnvGuard::capture(&[
            "HOME",
            "XDG_CONFIG_HOME",
            "XDG_CACHE_HOME",
            "TOKSCALE_CONFIG_DIR",
            SOURCE_CACHE_ABORT_POINT_ENV,
            SOURCE_CACHE_ABORT_PATHS_ENV,
            SOURCE_CACHE_ABORT_MARKER_ENV,
            "TOKSCALE_CODEX_MAX_DECODED_BYTES",
        ]);
        env.set("HOME", temp_home);
        env.set("XDG_CONFIG_HOME", temp_home.join(".config"));
        env.set("XDG_CACHE_HOME", temp_home.join(".cache"));
        // The three above isolate the cache on Unix and none of them reach
        // it on Windows: `paths::get_config_dir` resolves the Windows root
        // with `dirs::config_dir()`, a known-folder lookup that reads no
        // environment variable. Without this line every test here shared
        // one real `%APPDATA%\tokscale\cache`, so `SourceMessageCache::load`
        // returned its neighbours' shards along with its own and the entry
        // counts came out too high. `TOKSCALE_CONFIG_DIR` is the override
        // paths.rs documents for this case and is consulted first
        // everywhere; on Unix it names the directory the redirects above
        // already produced.
        env.set(
            "TOKSCALE_CONFIG_DIR",
            temp_home.join(".config").join("tokscale"),
        );
        env.remove(SOURCE_CACHE_ABORT_POINT_ENV);
        env.remove(SOURCE_CACHE_ABORT_PATHS_ENV);
        env.remove(SOURCE_CACHE_ABORT_MARKER_ENV);
        env.remove("TOKSCALE_CODEX_MAX_DECODED_BYTES");
        env
    }

    #[test]
    #[serial_test::serial]
    fn legacy_monolith_cache_is_removed_but_the_live_lock_is_not() {
        let temp_home = TempDir::new().unwrap();
        let _env = sandbox_cache_env(temp_home.path());

        let dir = cache_dir().expect("sandboxed cache dir");
        std::fs::create_dir_all(&dir).unwrap();

        let monolith = dir.join(LEGACY_MONOLITH_CACHE_FILENAME);
        // The lock shares the stem with the monolith and is still live, so the
        // cleanup has to be able to tell them apart.
        let lock = dir.join(CACHE_LOCK_FILENAME);
        let shards = dir.join(CACHE_SHARD_DIRNAME);
        std::fs::write(&monolith, b"v1 monolith payload").unwrap();
        std::fs::write(&lock, b"").unwrap();
        std::fs::create_dir_all(&shards).unwrap();

        remove_legacy_monolith_cache();

        assert!(!monolith.exists(), "the v1 monolith must be deleted");
        assert!(lock.exists(), "the live lock file must survive");
        assert!(shards.exists(), "the v2 shard directory must survive");
    }

    #[test]
    #[serial_test::serial]
    fn an_own_cache_starts_with_the_shards_this_version_can_read() {
        let temp_home = TempDir::new().unwrap();
        let _env = sandbox_cache_env(temp_home.path());
        let transcript = temp_home.path().join("session.jsonl");
        std::fs::write(&transcript, b"{}").unwrap();
        let claude = CacheIdentity::for_client(ClientId::Claude);
        write_test_source_shard(claude, &transcript, Vec::new());
        // What another version saved for a client: same place, unknown parser.
        let codex = CacheIdentity::for_client(ClientId::Codex);
        write_test_source_shard(codex, &transcript, Vec::new());
        let other = shard_path(
            &cache_shard_dir().unwrap(),
            &CacheKey::new(codex, &transcript).shard(),
        );
        let newer = bincode::options()
            .serialize(&CachedShardEnvelope {
                format_version: CODEX_CACHE_FORMAT_VERSION + 100,
                parser_namespace: codex.namespace.to_string(),
                parser_version: codex.parser_version + 100,
                payload: Vec::new(),
            })
            .unwrap();
        std::fs::write(&other, &newer).unwrap();

        let shared = cache_dir().unwrap();
        let own = shared.join("serve");
        // Left by a copy that was interrupted.
        let partial = own.join(format!("{CACHE_SHARD_DIRNAME}.partial"));
        std::fs::create_dir_all(partial.join("claude")).unwrap();
        std::fs::write(partial.join("claude/shard-00.bin"), b"half").unwrap();

        copy_readable_shards(&shared, &own).unwrap();

        let shard = |root: &Path, identity| {
            shard_path(
                &root.join(CACHE_SHARD_DIRNAME),
                &CacheKey::new(identity, &transcript).shard(),
            )
        };
        assert!(!partial.exists());
        assert!(matches!(
            read_shard(&shard(&own, claude), claude),
            ShardReadStatus::Loaded(entries) if entries.len() == 1
        ));
        assert!(!shard(&own, codex).exists());
        assert!(shard(&shared, claude).exists());
        assert_eq!(std::fs::read(&other).unwrap(), newer);

        // Later starts keep what the own cache has learned since.
        std::fs::remove_file(shard(&own, claude)).unwrap();
        copy_readable_shards(&shared, &own).unwrap();
        assert!(!shard(&own, claude).exists());
    }

    #[test]
    #[serial_test::serial]
    fn removing_the_legacy_monolith_is_idempotent_and_survives_a_missing_dir() {
        // Runs on every cache load, so the common case is that there is nothing
        // to delete -- and the cache dir may not exist yet on a first run.
        let temp_home = TempDir::new().unwrap();
        let _env = sandbox_cache_env(temp_home.path());

        remove_legacy_monolith_cache();
        remove_legacy_monolith_cache();

        let dir = cache_dir().expect("sandboxed cache dir");
        assert!(!dir.join(LEGACY_MONOLITH_CACHE_FILENAME).exists());
    }

    fn write_temp_file(content: &[u8]) -> NamedTempFile {
        let mut file = NamedTempFile::new().unwrap();
        file.write_all(content).unwrap();
        file.flush().unwrap();
        file
    }

    fn test_entry(identity: CacheIdentity, path: &Path, session_id: &str) -> CachedSourceEntry {
        CachedSourceEntry::new(
            identity,
            path,
            SourceFingerprint::from_path(path).unwrap(),
            vec![UnifiedMessage::new(
                identity.namespace,
                "gpt-5",
                "provider",
                session_id,
                1,
                TokenBreakdown {
                    input: 1,
                    output: 2,
                    cache_read: 3,
                    cache_write: 0,
                    cache_write_1h: 0,
                    reasoning: 0,
                },
                0.0,
            )],
            Vec::new(),
            None,
        )
    }

    fn legacy_v7_entry(entry: CachedSourceEntry) -> LegacyCachedSourceEntryV7 {
        LegacyCachedSourceEntryV7 {
            parser_namespace: entry.parser_namespace,
            parser_version: entry.parser_version,
            path: entry.path,
            fingerprint: entry.fingerprint,
            messages: entry.messages.into_iter().map(Into::into).collect(),
            fallback_timestamp_indices: entry.fallback_timestamp_indices,
            codex_incremental: entry.codex_incremental.map(Into::into),
            prime_accounting: entry.prime_accounting,
            opencode_incremental: entry.opencode_incremental,
        }
    }

    fn to_legacy_v7_messages(messages: Vec<UnifiedMessage>) -> Vec<LegacyUnifiedMessageV7> {
        messages.into_iter().map(Into::into).collect()
    }

    fn legacy_v8_entry(entry: CachedSourceEntry) -> LegacyCachedSourceEntryV8 {
        LegacyCachedSourceEntryV8 {
            parser_namespace: entry.parser_namespace,
            parser_version: entry.parser_version,
            path: entry.path,
            fingerprint: entry.fingerprint,
            messages: entry.messages.into_iter().map(Into::into).collect(),
            fallback_timestamp_indices: entry.fallback_timestamp_indices,
            codex_incremental: entry.codex_incremental.map(Into::into),
            prime_accounting: entry.prime_accounting,
            opencode_incremental: entry.opencode_incremental,
        }
    }

    fn legacy_v9_entry(entry: CachedSourceEntry) -> LegacyCachedSourceEntryV9 {
        LegacyCachedSourceEntryV9 {
            parser_namespace: entry.parser_namespace,
            parser_version: entry.parser_version,
            path: entry.path,
            fingerprint: entry.fingerprint,
            messages: entry.messages.into_iter().map(Into::into).collect(),
            fallback_timestamp_indices: entry.fallback_timestamp_indices,
            codex_incremental: entry.codex_incremental.map(Into::into),
            prime_accounting: entry.prime_accounting,
            opencode_incremental: entry.opencode_incremental,
        }
    }

    fn legacy_v6_entry(entry: CachedSourceEntry) -> LegacyCachedSourceEntryV6 {
        LegacyCachedSourceEntryV6 {
            parser_namespace: entry.parser_namespace,
            parser_version: entry.parser_version,
            path: entry.path,
            fingerprint: entry.fingerprint,
            messages: entry.messages.into_iter().map(Into::into).collect(),
            fallback_timestamp_indices: entry.fallback_timestamp_indices,
            codex_incremental: entry.codex_incremental.map(Into::into),
            prime_accounting: entry.prime_accounting,
            opencode_incremental: None,
        }
    }

    fn write_sources_in_distinct_shards(
        dir: &TempDir,
        identity: CacheIdentity,
    ) -> (PathBuf, PathBuf) {
        let first = dir.path().join("source-0.jsonl");
        std::fs::write(&first, b"source-0\n").unwrap();
        let first_shard = CacheKey::new(identity, &first).shard();

        for index in 1..=CACHE_SHARD_COUNT * 2 {
            let candidate = dir.path().join(format!("source-{index}.jsonl"));
            std::fs::write(&candidate, format!("source-{index}\n")).unwrap();
            if CacheKey::new(identity, &candidate).shard() != first_shard {
                return (first, candidate);
            }
        }

        panic!("failed to find paths in distinct cache shards");
    }

    fn write_sources_in_same_shard(dir: &TempDir, identity: CacheIdentity) -> (PathBuf, PathBuf) {
        let mut paths_by_shard = HashMap::new();
        for index in 0..=CACHE_SHARD_COUNT * 4 {
            let candidate = dir.path().join(format!("source-{index}.jsonl"));
            std::fs::write(&candidate, format!("source-{index}\n")).unwrap();
            let shard = CacheKey::new(identity, &candidate).shard();
            if let Some(first) = paths_by_shard.insert(shard, candidate.clone()) {
                return (first, candidate);
            }
        }

        panic!("failed to find paths in the same cache shard");
    }

    fn cache_shard_path(identity: CacheIdentity, path: &Path) -> PathBuf {
        let root = cache_shard_dir().unwrap();
        shard_path(&root, &CacheKey::new(identity, path).shard())
    }

    fn changed_rollout(path: &Path, previous: &SourceFingerprint) -> SourceFingerprint {
        match SourceFingerprint::check_codex_path(path, Some(previous)).unwrap() {
            FingerprintStatus::Changed(current) => current,
            FingerprintStatus::Unchanged => panic!("expected a changed rollout"),
        }
    }

    #[test]
    fn codex_warm_validation_detects_rewrite_with_restored_mtime() {
        let file = write_temp_file(b"alpha\n");
        let previous = SourceFingerprint::from_path(file.path()).unwrap();
        let modified = file.as_file().metadata().unwrap().modified().unwrap();
        for _ in 0..2 {
            assert_eq!(
                SourceFingerprint::check_codex_path(file.path(), Some(&previous)),
                Some(FingerprintStatus::Unchanged)
            );
        }
        fs::write(file.path(), b"bravo\n").unwrap();
        file.as_file().set_modified(modified).unwrap();
        assert_ne!(
            changed_rollout(file.path(), &previous).sample_hashes,
            previous.sample_hashes
        );
    }

    #[test]
    fn codex_warm_validation_does_not_hash_unchanged_rollouts() {
        let file = write_temp_file(&vec![b'a'; 4 * 1024 * 1024]);
        let path = file.path();
        let cached = SourceFingerprint::from_path(path).unwrap();
        let before = full_hash_call_count();
        for _ in 0..3 {
            assert_eq!(
                SourceFingerprint::check_codex_path(path, Some(&cached)),
                Some(FingerprintStatus::Unchanged),
            );
        }
        assert_eq!(full_hash_call_count(), before);
    }

    #[test]
    #[serial_test::serial]
    fn codex_reparses_malformed_rollout_repaired_with_same_size_and_mtime() {
        let home = TempDir::new().unwrap();
        let _env = sandbox_cache_env(home.path());
        let path = home
            .path()
            .join(".config/tokscale/headless/codex/repair.jsonl");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let valid = r#"{"type":"turn.completed","model":"gpt-5.4","usage":{"input_tokens":10,"output_tokens":5}}"#;
        fs::write(&path, format!("!{}\n", &valid[1..])).unwrap();
        let stamp = metadata_signature(&path).unwrap();
        let scan = || {
            crate::parse_all_messages_with_pricing_with_env_strategy(
                home.path().to_str().unwrap(),
                &["codex".into()],
                None,
                false,
                &crate::scanner::ScannerSettings::default(),
            )
        };
        assert!(scan().is_empty());
        let mut writer = File::create(&path).unwrap();
        writeln!(writer, "{valid}").unwrap();
        writer
            .set_modified(UNIX_EPOCH + std::time::Duration::from_nanos(stamp.1))
            .unwrap();
        assert_eq!(metadata_signature(&path).unwrap(), stamp);
        let repaired = scan();
        assert_eq!(repaired.len(), 1);
        assert_eq!(repaired[0].tokens.total(), 15);
        assert_eq!(scan(), repaired);
    }

    #[test]
    fn codex_growth_during_validation_replays_only_the_suffix_once() {
        use crate::sessions::codex::parse_codex_file_incremental;
        let row = |input| {
            serde_json::json!({
                "type": "event_msg",
                "payload": {"type": "token_count", "info": {
                    "total_token_usage": {"input_tokens": input, "output_tokens": 2}
                }}
            })
        };
        let context = r#"{"type":"turn_context","payload":{"model":"gpt-5.4"}}"#;
        let file = write_temp_file(format!("{context}\n{}\n", row(10)).as_bytes());
        let path = file.path();
        let first = parse_codex_file_incremental(path, 0, CodexParseState::default());
        assert_eq!(first.messages.len(), 1);
        let checkpoint =
            build_codex_incremental_cache(path, first.consumed_offset, first.state).unwrap();
        let original = SourceFingerprint::from_path(path).unwrap();
        let mut writer = OpenOptions::new().append(true).open(path).unwrap();
        writeln!(writer, "{}", row(20)).unwrap();
        writer
            .set_modified(UNIX_EPOCH + std::time::Duration::from_secs(1_750_000_000))
            .unwrap();
        let observed = changed_rollout(path, &original);
        writeln!(writer, "{}", row(30)).unwrap();
        writer
            .set_modified(UNIX_EPOCH + std::time::Duration::from_secs(1_780_000_000))
            .unwrap();
        let (suffix, verified) = crate::parse_codex_append(path, &checkpoint, observed).unwrap();
        assert_eq!(verified, SourceFingerprint::from_path(path).unwrap());
        assert_eq!(suffix.consumed_offset, verified.size);
        assert_eq!(verified.modified_ms(), 1_780_000_000_000);
        assert_eq!(suffix.messages[0].timestamp, verified.modified_ms());
        let complete = parse_codex_file_incremental(path, 0, CodexParseState::default());
        assert_eq!(complete.messages.len(), 3);
        assert_eq!(suffix.messages, complete.messages[1..]);
    }

    #[test]
    fn test_codex_prefix_matches_appended_file() {
        let file = write_temp_file(b"line-1\nline-2\n");
        let fingerprint = SourceFingerprint::from_path(file.path()).unwrap();
        let incremental_cache = build_codex_incremental_cache(
            file.path(),
            fingerprint.size,
            CodexParseState::default(),
        )
        .unwrap();

        let mut reopened = file.reopen().unwrap();
        reopened.seek(SeekFrom::End(0)).unwrap();
        reopened.write_all(b"line-3\n").unwrap();
        reopened.flush().unwrap();

        let current = changed_rollout(file.path(), &fingerprint);
        assert_eq!(current.content_hash, [0; 32]);
        let next = codex_append_fingerprint(file.path(), &incremental_cache, current).unwrap();
        assert_eq!(next, SourceFingerprint::from_path(file.path()).unwrap());
        assert!(codex_snapshot_matches(file.path(), &next));
        reopened.write_all(b"line-4\n").unwrap();
        assert!(!codex_snapshot_matches(file.path(), &next));
    }

    #[test]
    fn test_codex_incremental_cache_reuses_full_hash() {
        let file = write_temp_file(b"line-1\nline-2\n");
        let fingerprint = SourceFingerprint::from_path(file.path()).unwrap();
        let full_hashes_before = full_hash_call_count();

        let incremental_cache = build_codex_incremental_cache_with_prefix_hash(
            file.path(),
            fingerprint.size,
            CodexParseState::default(),
            fingerprint.content_hash,
        )
        .unwrap();

        assert_eq!(
            full_hash_call_count(),
            full_hashes_before,
            "a supplied Codex fingerprint must avoid a second whole-file SHA-256"
        );
        assert_eq!(incremental_cache.prefix_hash, fingerprint.content_hash);
        assert!(incremental_cache.ends_with_newline);
    }

    #[test]
    fn test_check_path_returns_unchanged_for_matching_metadata_and_samples() {
        let file = write_temp_file(&vec![b'a'; 32 * 1024]);
        let fingerprint = SourceFingerprint::from_path(file.path()).unwrap();
        let full_hashes_before = full_hash_call_count();

        let status = SourceFingerprint::check_path(file.path(), Some(&fingerprint)).unwrap();

        assert!(matches!(status, FingerprintStatus::Unchanged));
        assert_eq!(
            full_hash_call_count(),
            full_hashes_before,
            "an unchanged fingerprint must not compute a full SHA-256"
        );
    }

    #[test]
    fn test_check_path_returns_changed_when_sample_changes_with_same_metadata() {
        let original = vec![b'a'; 32 * 1024];
        let file = write_temp_file(&original);
        let fingerprint = SourceFingerprint::from_path(file.path()).unwrap();
        let original_signature = metadata_signature(file.path()).unwrap();
        let original_modified = std::fs::metadata(file.path()).unwrap().modified().unwrap();

        let mut rewritten = original;
        rewritten[0] = b'z';
        std::fs::write(file.path(), rewritten).unwrap();
        File::options()
            .write(true)
            .open(file.path())
            .unwrap()
            .set_times(std::fs::FileTimes::new().set_modified(original_modified))
            .unwrap();
        assert_eq!(metadata_signature(file.path()).unwrap(), original_signature);
        let full_hashes_before = full_hash_call_count();

        let status = SourceFingerprint::check_path(file.path(), Some(&fingerprint)).unwrap();

        let FingerprintStatus::Changed(changed) = status else {
            panic!("changed sample must rebuild the full fingerprint");
        };
        assert_ne!(changed, fingerprint);
        assert_eq!(
            full_hash_call_count(),
            full_hashes_before + 1,
            "a changed sample must rebuild the full fingerprint"
        );
    }

    #[test]
    fn test_generic_sources_skip_full_hash() {
        let original = vec![b'a'; 64 * 1024];
        let file = write_temp_file(&original);
        let fingerprint = SourceFingerprint::from_path(file.path()).unwrap();
        let original_signature = metadata_signature(file.path()).unwrap();
        let original_modified = std::fs::metadata(file.path()).unwrap().modified().unwrap();

        let mut rewritten = original;
        rewritten[0] = b'z';
        std::fs::write(file.path(), rewritten).unwrap();
        File::options()
            .write(true)
            .open(file.path())
            .unwrap()
            .set_times(std::fs::FileTimes::new().set_modified(original_modified))
            .unwrap();
        assert_eq!(metadata_signature(file.path()).unwrap(), original_signature);

        let full_hashes_before = full_hash_call_count();
        let status =
            SourceFingerprint::check_path_samples_only(file.path(), Some(&fingerprint)).unwrap();
        let FingerprintStatus::Changed(changed) = status else {
            panic!("changed sample must invalidate a generic source");
        };
        assert_eq!(
            full_hash_call_count(),
            full_hashes_before,
            "generic source fingerprints must not compute a whole-file SHA-256"
        );
        assert_eq!(changed.content_hash, [0_u8; 32]);

        let full_hashes_before = full_hash_call_count();
        let cold = SourceFingerprint::check_path_samples_only(file.path(), None).unwrap();
        let FingerprintStatus::Changed(cold) = cold else {
            panic!("an uncached generic source must build a fingerprint");
        };
        assert_eq!(full_hash_call_count(), full_hashes_before);
        assert_eq!(cold.content_hash, [0_u8; 32]);
    }

    #[test]
    fn test_sqlite_fingerprint_skips_full_hash() {
        let file = write_temp_file(&vec![b'a'; 64 * 1024]);
        let full_hashes_before = full_hash_call_count();

        let fingerprint = SourceFingerprint::from_sqlite_path(file.path()).unwrap();

        assert_eq!(
            full_hash_call_count(),
            full_hashes_before,
            "a SQLite fingerprint must not compute a whole-file SHA-256"
        );
        assert_eq!(
            fingerprint.content_hash, [0_u8; 32],
            "a SQLite fingerprint stores a zero content_hash sentinel"
        );
        assert!(
            !fingerprint.sample_hashes.is_empty(),
            "samples still guard SQLite change detection"
        );
    }

    #[test]
    fn test_sqlite_check_detects_change_without_full_hash() {
        let original = vec![b'a'; 64 * 1024];
        let file = write_temp_file(&original);
        let fingerprint = SourceFingerprint::from_sqlite_path(file.path()).unwrap();

        // Unchanged: metadata + samples match, no full hash.
        let full_hashes_before = full_hash_call_count();
        let status = SourceFingerprint::check_sqlite_path(file.path(), Some(&fingerprint)).unwrap();
        assert!(matches!(status, FingerprintStatus::Unchanged));

        // Changed: a same-size rewrite with a rolled-back mtime is still caught
        // by the samples, and still without a whole-file hash.
        let original_modified = std::fs::metadata(file.path()).unwrap().modified().unwrap();
        let mut rewritten = original;
        rewritten[0] = b'z';
        std::fs::write(file.path(), rewritten).unwrap();
        File::options()
            .write(true)
            .open(file.path())
            .unwrap()
            .set_times(std::fs::FileTimes::new().set_modified(original_modified))
            .unwrap();

        let status = SourceFingerprint::check_sqlite_path(file.path(), Some(&fingerprint)).unwrap();
        assert!(matches!(status, FingerprintStatus::Changed(_)));
        assert_eq!(
            full_hash_call_count(),
            full_hashes_before,
            "SQLite change detection must never compute a whole-file SHA-256"
        );
    }

    #[test]
    fn test_source_fingerprint_changes_for_same_size_rewrite() {
        let file = write_temp_file(b"aaaa\nbbbb\ncccc\n");
        let before = SourceFingerprint::from_path(file.path()).unwrap();

        std::fs::write(file.path(), b"aaaa\nzzzz\ncccc\n").unwrap();

        let after = SourceFingerprint::from_path(file.path()).unwrap();
        assert_ne!(before, after);
    }

    #[test]
    fn test_source_fingerprint_changes_for_large_same_size_unsampled_rewrite() {
        let mut original = vec![b'a'; 128 * 1024];
        original.extend_from_slice(b"\n");
        let file = write_temp_file(&original);
        let before = SourceFingerprint::from_path(file.path()).unwrap();

        let mut rewritten = original.clone();
        rewritten[73 * 1024] = b'z';
        std::fs::write(file.path(), &rewritten).unwrap();

        let after = SourceFingerprint::from_path(file.path()).unwrap();
        assert_ne!(before, after);
    }

    #[test]
    fn test_sqlite_source_fingerprint_tracks_sidecar_changes() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("history.db");
        std::fs::write(&db_path, b"main-db").unwrap();

        let base = SourceFingerprint::from_sqlite_path(&db_path).unwrap();

        let wal_path = append_path_suffix(&db_path, "-wal");
        std::fs::write(&wal_path, b"wal-1").unwrap();
        let with_wal = SourceFingerprint::from_sqlite_path(&db_path).unwrap();
        assert_ne!(base, with_wal);

        std::fs::write(&wal_path, b"wal-2").unwrap();
        let updated_wal = SourceFingerprint::from_sqlite_path(&db_path).unwrap();
        assert_ne!(with_wal, updated_wal);

        let before_shm = SourceFingerprint::from_sqlite_path(&db_path).unwrap();
        let shm_path = append_path_suffix(&db_path, "-shm");
        std::fs::write(&shm_path, b"shm-1").unwrap();
        let with_shm = SourceFingerprint::from_sqlite_path(&db_path).unwrap();
        assert_eq!(before_shm, with_shm);
    }

    #[test]
    fn test_devin_desktop_fingerprint_tracks_cli_lookup_database_and_wal() {
        let dir = TempDir::new().unwrap();
        let desktop_path = dir.path().join("desktop.ndjson");
        let db_path = dir.path().join("sessions.db");
        std::fs::write(&desktop_path, b"desktop usage\n").unwrap();
        std::fs::write(&db_path, b"lookup-one").unwrap();

        let fingerprint = match SourceFingerprint::check_devin_desktop_path_samples_only(
            &desktop_path,
            std::slice::from_ref(&db_path),
            None,
        )
        .unwrap()
        {
            FingerprintStatus::Changed(fingerprint) => fingerprint,
            FingerprintStatus::Unchanged => panic!("an uncached source must build a fingerprint"),
        };
        assert!(matches!(
            SourceFingerprint::check_devin_desktop_path_samples_only(
                &desktop_path,
                std::slice::from_ref(&db_path),
                Some(&fingerprint),
            ),
            Some(FingerprintStatus::Unchanged)
        ));

        std::fs::write(&db_path, b"lookup-two").unwrap();
        let changed = SourceFingerprint::check_devin_desktop_path_samples_only(
            &desktop_path,
            std::slice::from_ref(&db_path),
            Some(&fingerprint),
        )
        .unwrap();
        let fingerprint = match changed {
            FingerprintStatus::Changed(fingerprint) => fingerprint,
            FingerprintStatus::Unchanged => panic!("a lookup database rewrite must invalidate"),
        };

        std::fs::write(append_path_suffix(&db_path, "-wal"), b"wal").unwrap();
        assert!(matches!(
            SourceFingerprint::check_devin_desktop_path_samples_only(
                &desktop_path,
                std::slice::from_ref(&db_path),
                Some(&fingerprint),
            ),
            Some(FingerprintStatus::Changed(_))
        ));
    }

    #[test]
    #[serial_test::serial]
    fn hindsight_rebuilds_stale_cache_counts_and_hit_rate_coverage() {
        let temp_home = TempDir::new().unwrap();
        let _cache_env = sandbox_cache_env(temp_home.path());
        let source_root = TempDir::new().unwrap();
        let usage = source_root.path().join(".hindsight/usage");
        std::fs::create_dir_all(&usage).unwrap();
        let source = usage.join("2026-09.jsonl");
        std::fs::write(
            &source,
            br#"{"id":"cached-request","provider":"openai","model":"gpt-test","started_at":"2026-09-01T08:16:51Z","input_tokens":100,"output_tokens":20,"cached_tokens":40}
{"id":"unknown-cache","provider":"openai","model":"gpt-test","started_at":"2026-09-01T08:16:52Z","input_tokens":60,"output_tokens":10}
{"id":"invalid-subset","provider":"openai","model":"gpt-test","started_at":"2026-09-01T08:16:53Z","input_tokens":10,"output_tokens":20,"cached_tokens":40}"#,
        )
        .unwrap();
        let current_identity = CacheIdentity::for_client(ClientId::Hindsight);
        let fingerprint = SourceFingerprint::from_path_with_related_mode(
            &source,
            std::iter::empty(),
            ContentHashMode::SamplesOnly,
        )
        .unwrap();
        let fresh = crate::sessions::hindsight::parse_hindsight_file(&source);
        let shard_path = cache_shard_path(current_identity, &source);
        ensure_cache_dir(shard_path.parent().unwrap()).unwrap();
        for parser_version in [1, 3] {
            let stale_identity = CacheIdentity {
                namespace: current_identity.namespace,
                parser_version,
            };
            let mut stale_messages = fresh.clone();
            if parser_version == 1 {
                stale_messages[0].tokens.input = 100;
                stale_messages[1].cache_hit_rate_incomplete = false;
            }
            stale_messages[2].cache_hit_rate_incomplete = false;
            let stale_entry = CachedSourceEntry::new(
                stale_identity,
                &source,
                fingerprint.clone(),
                stale_messages,
                Vec::new(),
                None,
            );
            write_shard_with_limit(
                &shard_path,
                stale_identity,
                &[stale_entry],
                MAX_CACHE_SHARD_BYTES,
            )
            .unwrap();
            assert!(matches!(
                read_shard(&shard_path, stale_identity),
                ShardReadStatus::Loaded(_)
            ));
            assert!(
                matches!(
                    read_shard(&shard_path, current_identity),
                    ShardReadStatus::Stale
                ),
                "the v{parser_version} shard should be stale for the current parser"
            );

            let mut rebuilt = crate::parse_all_messages_with_pricing_with_env_strategy(
                source_root.path().to_str().unwrap(),
                &["hindsight".to_string()],
                None,
                false,
                &crate::scanner::ScannerSettings::default(),
            );
            rebuilt.sort_by_key(|m| m.timestamp);
            assert_eq!(rebuilt.len(), 3);
            assert_eq!(rebuilt[0].tokens.input, 60);
            assert_eq!(rebuilt[0].tokens.total(), 120);
            assert!(!rebuilt[0].cache_hit_rate_incomplete);
            assert!(rebuilt[1].cache_hit_rate_incomplete);
            assert!(rebuilt[2].cache_hit_rate_incomplete);
            let warm = SourceMessageCache::load();
            let cached = warm.get(current_identity, &source).unwrap();
            assert_eq!(cached.fingerprint, fingerprint);
            assert_eq!(cached.messages, fresh);
        }
    }

    #[test]
    #[serial_test::serial]
    fn advisor_usage_rebuilds_warm_claude_and_mirror_caches_without_losing_history() {
        use std::sync::atomic::Ordering::Relaxed;
        for mirror in [false, true] {
            let cache_home = TempDir::new().unwrap();
            let _env = sandbox_cache_env(cache_home.path());
            let source_home = TempDir::new().unwrap();
            let config = if mirror {
                let variant = source_home.path().join(".cc-mirror/anthropic-mirror");
                let config = variant.join("config");
                std::fs::create_dir_all(&variant).unwrap();
                std::fs::write(
                    variant.join("variant.json"),
                    serde_json::json!({
                        "name": "anthropic-mirror", "provider": "anthropic", "configDir": config
                    })
                    .to_string(),
                )
                .unwrap();
                config
            } else {
                source_home.path().join(".claude")
            };
            let source = config.join("projects/repro/live.jsonl");
            std::fs::create_dir_all(source.parent().unwrap()).unwrap();
            let record = r#"{"type":"assistant","timestamp":"2026-10-02T20:10:51.000Z","requestId":"req_adv","message":{"id":"msg_adv","model":"claude-opus-5-5","usage":{"input_tokens":4,"output_tokens":779,"iterations":[{"type":"advisor_message","model":"claude-fable-5-1","input_tokens":114995,"output_tokens":2343}]}}}"#;
            std::fs::write(&source, record).unwrap();
            let parsed = crate::sessions::claudecode::parse_claude_file_with_home(
                &source,
                Some(source_home.path()),
            );
            let main = parsed[0].clone();
            let mut compacted = main.clone();
            compacted.dedup_key = Some("msg_compacted:req_old".to_string());
            compacted.tokens.input = 7;
            compacted.tokens.output = 3;
            let identity = CacheIdentity::for_client(ClientId::Claude);
            let fingerprint = SourceFingerprint::from_claude_code_path_with_home(
                &source,
                Some(source_home.path()),
            )
            .unwrap();
            // Seed the exact old marker and parent-only output of the prior parser.
            let entry = CachedSourceEntry::new(
                identity,
                &source,
                fingerprint.clone(),
                vec![main, compacted],
                vec![1, usize::MAX],
                None,
            );
            let path = cache_shard_path(identity, &source);
            ensure_cache_dir(path.parent().unwrap()).unwrap();
            write_shard_with_limit(&path, identity, &[entry], MAX_CACHE_SHARD_BYTES).unwrap();
            let old = SourceMessageCache::load();
            let entry = old.get(identity, &source).unwrap();
            assert!(entry.needs_retention_provenance_migration());
            assert_eq!(
                entry.messages.len(),
                2,
                "history must remain readable before rebuilding"
            );
            let scan = || {
                let mut messages = crate::parse_all_messages_with_pricing_with_env_strategy(
                    source_home.path().to_str().unwrap(),
                    &["claude".to_string()],
                    None,
                    false,
                    &crate::scanner::ScannerSettings::default(),
                );
                messages.sort_by(|a, b| a.dedup_key.cmp(&b.dedup_key));
                messages
            };
            let rebuilt = scan();
            assert_eq!(rebuilt.len(), 3);
            assert_eq!(rebuilt.iter().map(|m| m.tokens.input).sum::<i64>(), 115006);
            assert_eq!(rebuilt.iter().map(|m| m.message_count).sum::<i32>(), 2);
            let advisor = rebuilt
                .iter()
                .find(|m| m.model_id == "claude-fable-5-1")
                .unwrap();
            assert_eq!(advisor.tokens.output, 2343);
            assert_eq!(
                advisor.client,
                if mirror {
                    "cc-mirror/anthropic-mirror"
                } else {
                    "claude"
                }
            );
            let cache = SourceMessageCache::load();
            let entry = cache.get(identity, &source).unwrap();
            assert_eq!(
                entry.fingerprint, fingerprint,
                "upgrade must reparse unchanged bytes"
            );
            assert!(!entry.needs_retention_provenance_migration());
            assert_eq!(
                entry.retained_message_keys(),
                HashSet::from(["msg_compacted:req_old".to_string()])
            );
            let rebuilds = crate::RETENTION_PROVENANCE_REBUILDS.load(Relaxed);
            assert_eq!(scan(), rebuilt);
            assert_eq!(
                crate::RETENTION_PROVENANCE_REBUILDS.load(Relaxed),
                rebuilds,
                "subsequent scans must be warm hits"
            );
            std::fs::write(source.with_file_name("fork.jsonl"), record).unwrap();
            let forked = scan();
            let usage = |messages: &[UnifiedMessage]| {
                messages
                    .iter()
                    .map(|m| {
                        (
                            m.dedup_key.clone(),
                            m.model_id.clone(),
                            m.tokens.clone(),
                            m.message_count,
                        )
                    })
                    .collect::<Vec<_>>()
            };
            // The first sorted live copy owns session attribution; usage is stable.
            assert_eq!(
                usage(&forked),
                usage(&rebuilt),
                "fork copies must not count advisors twice"
            );
        }
    }

    #[test]
    #[serial_test::serial]
    fn cline_input_rebuilds_predecessor_cache_for_unchanged_transcript() {
        let home = TempDir::new().unwrap();
        let _env = sandbox_cache_env(home.path());
        let session = home.path().join(".cline/data/sessions/s1");
        fs::create_dir_all(&session).unwrap();
        let path = session.join("s1.messages.json");
        fs::write(&path, r#"{"sessionId":"s1","messages":[{"id":"a1","role":"assistant","ts":1786406085634,"modelInfo":{"id":"deepseek-v4-flash","provider":"opencode-go"},"metrics":{"inputTokens":10,"outputTokens":10,"cacheReadTokens":100,"cacheWriteTokens":50,"cost":0.01}}]}"#).unwrap();
        let fingerprint = match SourceFingerprint::check_cline_path_samples_only(&path, None) {
            Some(FingerprintStatus::Changed(fingerprint)) => fingerprint,
            other => panic!("expected initial fingerprint, got {other:?}"),
        };
        let identity = CacheIdentity::for_client(ClientId::Cline);
        let predecessor = CacheIdentity {
            namespace: identity.namespace,
            parser_version: crate::sessions::roocode::ROO_KILO_TASK_LOG_PARSER_BASE_VERSION + 2,
        };
        let mut legacy = crate::sessions::cline::parse_cline_file(&path);
        assert_eq!(legacy.len(), 1);
        legacy[0].tokens.input = -140;
        let entry = CachedSourceEntry::new(
            predecessor,
            &path,
            fingerprint.clone(),
            legacy,
            Vec::new(),
            None,
        );
        let shard = cache_shard_path(identity, &path);
        ensure_cache_dir(shard.parent().unwrap()).unwrap();
        write_shard_with_limit(&shard, predecessor, &[entry], MAX_CACHE_SHARD_BYTES).unwrap();

        let parsed = crate::parse_all_messages_with_pricing_with_env_strategy(
            home.path().to_str().unwrap(),
            &["cline".to_string()],
            None,
            false,
            &crate::scanner::ScannerSettings::default(),
        );
        assert_eq!(parsed.len(), 1);
        assert_eq!(
            parsed[0].tokens.input, 0,
            "unchanged warm sources must not retain negative input"
        );
        assert_eq!(parsed[0].tokens.total(), 160);
        assert!(matches!(
            SourceFingerprint::check_cline_path_samples_only(&path, Some(&fingerprint)),
            Some(FingerprintStatus::Unchanged)
        ));
        let cache = SourceMessageCache::load();
        let rebuilt = cache.get(identity, &path).unwrap();
        assert_eq!(rebuilt.parser_version, identity.parser_version);
        assert_eq!(rebuilt.messages, parsed);
        let warm = crate::parse_all_messages_with_pricing_with_env_strategy(
            home.path().to_str().unwrap(),
            &["cline".to_string()],
            None,
            false,
            &crate::scanner::ScannerSettings::default(),
        );
        assert_eq!(warm, parsed);
        assert_eq!(cache.get(identity, &path).unwrap().messages, parsed);
    }

    #[test]
    fn test_devin_parser_versions_invalidate_v5_row_stats_entries() {
        assert_eq!(parser_version(ClientId::DevinCli), 8);
        assert_eq!(parser_version(ClientId::DevinDesktop), 4);
    }

    #[test]
    #[serial_test::serial]
    fn devin_cli_rebuilds_predecessor_v7_cache_for_unchanged_sqlite() {
        let home = TempDir::new().unwrap();
        let _env = sandbox_cache_env(home.path());
        let db_path = home.path().join(".local/share/devin/cli/sessions.db");
        fs::create_dir_all(db_path.parent().unwrap()).unwrap();

        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "PRAGMA journal_mode=WAL;
             CREATE TABLE sessions (id TEXT PRIMARY KEY, model TEXT, working_directory TEXT, title TEXT);
             CREATE TABLE message_nodes (row_id INTEGER PRIMARY KEY, session_id TEXT, chat_message TEXT, created_at INTEGER);
             INSERT INTO sessions VALUES (
                 'sess-fusion',
                 'fusion-claude-opus-4-6-medium-sidekick-swe-2-medium',
                 '/tmp/devin-project',
                 'Fusion task'
             );",
        )
        .unwrap();
        // Row without generation_model: v7 fell back to the composite Fusion
        // profile string, while v8 skips composite routing profiles.
        conn.execute(
            "INSERT INTO message_nodes (session_id, chat_message, created_at) VALUES ('sess-fusion', ?1, 1700000000)",
            [serde_json::json!({
                "role": "assistant",
                "metadata": {
                    "request_id": "req-fusion-only",
                    "metrics": {"input_tokens": 120, "output_tokens": 30}
                }
            })
            .to_string()],
        )
        .unwrap();
        // Row with concrete generation_model: kept by v8.
        conn.execute(
            "INSERT INTO message_nodes (session_id, chat_message, created_at) VALUES ('sess-fusion', ?1, 1700000010)",
            [serde_json::json!({
                "role": "assistant",
                "metadata": {
                    "request_id": "req-concrete",
                    "generation_model": "claude-opus-4-6",
                    "metrics": {"input_tokens": 80, "output_tokens": 15}
                }
            })
            .to_string()],
        )
        .unwrap();

        let identity = CacheIdentity::for_client(ClientId::DevinCli);
        assert_eq!(identity.parser_version, 8);
        let predecessor = CacheIdentity {
            namespace: identity.namespace,
            parser_version: 7,
        };
        let current_messages = crate::sessions::devin::parse_devin_cli_sqlite(&db_path);
        assert_eq!(current_messages.len(), 1);
        let fingerprint = SourceFingerprint::from_sqlite_path(&db_path).unwrap();

        let mut stale_v7_row = current_messages[0].clone();
        stale_v7_row.model_id = "fusion-claude-opus-4-6-medium-sidekick-swe-2-medium".into();
        stale_v7_row.tokens.input = 120;
        stale_v7_row.tokens.output = 30;
        stale_v7_row.dedup_key = Some("devin-cli:sess-fusion:request:req-fusion-only".to_string());
        let legacy_messages = vec![stale_v7_row, current_messages[0].clone()];

        let entry = CachedSourceEntry::new(
            predecessor,
            &db_path,
            fingerprint.clone(),
            legacy_messages,
            Vec::new(),
            None,
        );
        let shard = cache_shard_path(identity, &db_path);
        ensure_cache_dir(shard.parent().unwrap()).unwrap();
        write_shard_with_limit(&shard, predecessor, &[entry], MAX_CACHE_SHARD_BYTES).unwrap();
        assert!(matches!(
            read_shard(&shard, identity),
            ShardReadStatus::Stale
        ));

        let scan = || {
            crate::parse_all_messages_with_pricing_with_env_strategy(
                home.path().to_str().unwrap(),
                &["devin-cli".to_string()],
                None,
                false,
                &crate::scanner::ScannerSettings::default(),
            )
        };
        let rebuilt = scan();
        assert_eq!(
            rebuilt.len(),
            1,
            "unchanged v7 shard must be reparsed so composite Fusion fallback rows are dropped"
        );
        assert_eq!(rebuilt[0].model_id, "claude-opus-4-6");
        assert_eq!(rebuilt[0].tokens.input, 80);
        assert_eq!(rebuilt[0].tokens.output, 15);
        assert!(matches!(
            SourceFingerprint::check_sqlite_path(&db_path, Some(&fingerprint)),
            Some(FingerprintStatus::Unchanged)
        ));

        let cache = SourceMessageCache::load();
        let persisted = cache.get(identity, &db_path).unwrap();
        assert_eq!(persisted.parser_version, 8);
        assert_eq!(persisted.messages, rebuilt);
        assert_eq!(scan(), rebuilt);
    }

    #[test]
    #[serial_test::serial]
    fn devin_desktop_rebuilds_predecessor_v2_cache_for_unchanged_ndjson() {
        let home = TempDir::new().unwrap();
        let _env = sandbox_cache_env(home.path());

        let meta_path = home
            .path()
            .join(".local/share/devin/cli/sessions/cli-meta-1/meta.json");
        fs::create_dir_all(meta_path.parent().unwrap()).unwrap();
        fs::write(
            &meta_path,
            r#"{"id":"cli-meta-1","title":"Build the release","model":"claude-opus-4-6","working_directory":"/tmp/devin-ws"}"#,
        )
        .unwrap();

        let ndjson_path = home
            .path()
            .join("Library/Application Support/Devin/User/acp-events/desktop-session.ndjson");
        fs::create_dir_all(ndjson_path.parent().unwrap()).unwrap();
        fs::write(
            &ndjson_path,
            concat!(
                r#"{"notification":{"sessionUpdate":"session_info_update","title":"Build the release"}}"#,
                "\n",
                r#"{"notification":{"sessionUpdate":"usage_update","_meta":{"cognition.ai/inputTokens":100,"cognition.ai/outputTokens":20,"cognition.ai/cachedReadTokens":10}}}"#,
                "\n"
            ),
        )
        .unwrap();

        let identity = CacheIdentity::for_client(ClientId::DevinDesktop);
        assert_eq!(identity.parser_version, 4);
        let predecessor = CacheIdentity {
            namespace: identity.namespace,
            parser_version: 2,
        };
        let lookup_paths = vec![meta_path.clone()];
        let fingerprint = match SourceFingerprint::check_devin_desktop_path_samples_only(
            &ndjson_path,
            &lookup_paths,
            None,
        ) {
            Some(FingerprintStatus::Changed(fp)) => fp,
            other => panic!("expected initial desktop fingerprint, got {other:?}"),
        };

        let lookup = crate::sessions::devin::load_devin_desktop_session_lookup(&lookup_paths);
        let mut legacy =
            crate::sessions::devin::parse_devin_desktop_ndjson_with_lookup(&ndjson_path, &lookup);
        assert_eq!(legacy.len(), 1);
        // Simulate predecessor v2 output that did not resolve CLI meta.json
        // lookups and could carry a composite Fusion routing profile.
        legacy[0].session_id = "desktop-session".into();
        legacy[0].model_id = "fusion-claude-opus-4-6-medium-sidekick-swe-2-medium".into();
        legacy[0].workspace_key = None;

        let entry = CachedSourceEntry::new(
            predecessor,
            &ndjson_path,
            fingerprint.clone(),
            legacy,
            Vec::new(),
            None,
        );
        let shard = cache_shard_path(identity, &ndjson_path);
        ensure_cache_dir(shard.parent().unwrap()).unwrap();
        write_shard_with_limit(&shard, predecessor, &[entry], MAX_CACHE_SHARD_BYTES).unwrap();
        assert!(matches!(
            read_shard(&shard, identity),
            ShardReadStatus::Stale
        ));

        let scan = || {
            crate::parse_all_messages_with_pricing_with_env_strategy(
                home.path().to_str().unwrap(),
                &["devin-desktop".to_string()],
                None,
                false,
                &crate::scanner::ScannerSettings::default(),
            )
        };
        let rebuilt = scan();
        assert_eq!(rebuilt.len(), 1);
        assert_eq!(
            rebuilt[0].session_id, "cli-meta-1",
            "unchanged v2 desktop shard must reparse with CLI meta.json lookup"
        );
        assert_eq!(rebuilt[0].model_id, "claude-opus-4-6");
        assert_eq!(rebuilt[0].workspace_key.as_deref(), Some("/tmp/devin-ws"));
        assert!(matches!(
            SourceFingerprint::check_devin_desktop_path_samples_only(
                &ndjson_path,
                &lookup_paths,
                Some(&fingerprint),
            ),
            Some(FingerprintStatus::Unchanged)
        ));

        let cache = SourceMessageCache::load();
        let persisted = cache.get(identity, &ndjson_path).unwrap();
        assert_eq!(persisted.parser_version, 4);
        assert_eq!(persisted.messages, rebuilt);
        assert_eq!(scan(), rebuilt);
    }

    #[test]
    #[serial_test::serial]
    fn devin_desktop_rebuilds_predecessor_v3_cache_for_negative_input() {
        let home = TempDir::new().unwrap();
        let _env = sandbox_cache_env(home.path());

        let meta_path = home
            .path()
            .join(".local/share/devin/cli/sessions/cli-meta-bounded/meta.json");
        fs::create_dir_all(meta_path.parent().unwrap()).unwrap();
        fs::write(
            &meta_path,
            r#"{"id":"cli-meta-bounded","title":"Bounded cache read","model":"claude-opus-4-6","working_directory":"/tmp/devin-ws"}"#,
        )
        .unwrap();

        let ndjson_path = home
            .path()
            .join("Library/Application Support/Devin/User/acp-events/desktop-bounded.ndjson");
        fs::create_dir_all(ndjson_path.parent().unwrap()).unwrap();
        fs::write(
            &ndjson_path,
            concat!(
                r#"{"notification":{"sessionUpdate":"session_info_update","title":"Bounded cache read"}}"#,
                "\n",
                r#"{"notification":{"sessionUpdate":"usage_update","_meta":{"cognition.ai/inputTokens":100,"cognition.ai/outputTokens":25,"cognition.ai/cachedReadTokens":120}}}"#,
                "\n"
            ),
        )
        .unwrap();

        let identity = CacheIdentity::for_client(ClientId::DevinDesktop);
        assert_eq!(identity.parser_version, 4);
        let predecessor = CacheIdentity {
            namespace: identity.namespace,
            parser_version: 3,
        };
        let lookup_paths = vec![meta_path.clone()];
        let fingerprint = match SourceFingerprint::check_devin_desktop_path_samples_only(
            &ndjson_path,
            &lookup_paths,
            None,
        ) {
            Some(FingerprintStatus::Changed(fp)) => fp,
            other => panic!("expected initial desktop fingerprint, got {other:?}"),
        };

        let lookup = crate::sessions::devin::load_devin_desktop_session_lookup(&lookup_paths);
        let mut legacy =
            crate::sessions::devin::parse_devin_desktop_ndjson_with_lookup(&ndjson_path, &lookup);
        assert_eq!(legacy.len(), 1);
        // Simulate predecessor v3 output where input.saturating_sub(cache_read)
        // produced a negative input count and uncapped cache_read.
        legacy[0].tokens.input = -20;
        legacy[0].tokens.cache_read = 120;

        let entry = CachedSourceEntry::new(
            predecessor,
            &ndjson_path,
            fingerprint.clone(),
            legacy,
            Vec::new(),
            None,
        );
        let shard = cache_shard_path(identity, &ndjson_path);
        ensure_cache_dir(shard.parent().unwrap()).unwrap();
        write_shard_with_limit(&shard, predecessor, &[entry], MAX_CACHE_SHARD_BYTES).unwrap();
        assert!(matches!(
            read_shard(&shard, identity),
            ShardReadStatus::Stale
        ));

        let scan = || {
            crate::parse_all_messages_with_pricing_with_env_strategy(
                home.path().to_str().unwrap(),
                &["devin-desktop".to_string()],
                None,
                false,
                &crate::scanner::ScannerSettings::default(),
            )
        };
        let rebuilt = scan();
        assert_eq!(rebuilt.len(), 1);
        assert_eq!(rebuilt[0].tokens.input, 0);
        assert_eq!(rebuilt[0].tokens.cache_read, 100);
        assert_eq!(rebuilt[0].tokens.output, 25);
        assert_eq!(rebuilt[0].tokens.total(), 125);
        assert!(matches!(
            SourceFingerprint::check_devin_desktop_path_samples_only(
                &ndjson_path,
                &lookup_paths,
                Some(&fingerprint),
            ),
            Some(FingerprintStatus::Unchanged)
        ));

        let cache = SourceMessageCache::load();
        let persisted = cache.get(identity, &ndjson_path).unwrap();
        assert_eq!(persisted.parser_version, 4);
        assert_eq!(persisted.messages, rebuilt);
        assert_eq!(scan(), rebuilt);
    }

    #[test]
    fn test_devin_cli_log_fingerprint_invalidates_when_sibling_meta_changes() {
        let dir = TempDir::new().unwrap();
        let session_dir = dir.path().join("sessions/sess-1");
        fs::create_dir_all(&session_dir).unwrap();
        let log_path = session_dir.join("log.jsonl");
        let meta_path = session_dir.join("meta.json");
        fs::write(&log_path, "{\"kind\":\"node\"}\n").unwrap();

        // Initially absent meta.json produces a stable exact fingerprint.
        let fp_no_meta = match SourceFingerprint::check_devin_cli_log_path(&log_path, None).unwrap()
        {
            FingerprintStatus::Changed(fp) => fp,
            FingerprintStatus::Unchanged => panic!("initial check must report Changed"),
        };
        assert_ne!(
            fp_no_meta.content_hash, [0_u8; 32],
            "exact log fingerprint must carry full SHA-256 content_hash"
        );
        assert_eq!(
            SourceFingerprint::check_devin_cli_log_path(&log_path, Some(&fp_no_meta)),
            Some(FingerprintStatus::Unchanged)
        );

        // Creating sibling meta.json invalidates even though log.jsonl is untouched.
        fs::write(&meta_path, r#"{"id":"sess-1","model":"gpt-5"}"#).unwrap();
        let fp_with_meta = match SourceFingerprint::check_devin_cli_log_path(
            &log_path,
            Some(&fp_no_meta),
        )
        .unwrap()
        {
            FingerprintStatus::Changed(fp) => fp,
            FingerprintStatus::Unchanged => {
                panic!("creating meta.json must invalidate cache")
            }
        };
        assert_eq!(
            SourceFingerprint::check_devin_cli_log_path(&log_path, Some(&fp_with_meta)),
            Some(FingerprintStatus::Unchanged)
        );

        // In-place edits in an unsampled byte window of log.jsonl or meta.json
        // with preserved size, mtime, and sample hashes must still invalidate.
        let head_pad = "a".repeat(5_000);
        let tail_pad = "b".repeat(35_000);
        let log_v1 = format!("{{\"kind\":\"event\",\"h\":\"{head_pad}\"}}\n{{\"kind\":\"node\",\"v\":1000}}\n{{\"kind\":\"event\",\"t\":\"{tail_pad}\"}}\n");
        let log_v2 = format!("{{\"kind\":\"event\",\"h\":\"{head_pad}\"}}\n{{\"kind\":\"node\",\"v\":2000}}\n{{\"kind\":\"event\",\"t\":\"{tail_pad}\"}}\n");
        let meta_v1 = format!("{{\"id\":\"sess-1\",\"h\":\"{head_pad}\",\"model\":\"claude-sonnet-4-5\",\"t\":\"{tail_pad}\"}}");
        let meta_v2 = format!("{{\"id\":\"sess-1\",\"h\":\"{head_pad}\",\"model\":\"claude-sonnet-4-6\",\"t\":\"{tail_pad}\"}}");
        assert_eq!(log_v1.len(), log_v2.len());
        assert_eq!(meta_v1.len(), meta_v2.len());

        fs::write(&log_path, &log_v1).unwrap();
        fs::write(&meta_path, &meta_v1).unwrap();
        let fp_large = match SourceFingerprint::check_devin_cli_log_path(&log_path, None).unwrap() {
            FingerprintStatus::Changed(fp) => fp,
            FingerprintStatus::Unchanged => panic!("expected Changed"),
        };

        // Rewrite log.jsonl in place while preserving mtime.
        let log_mtime = fs::metadata(&log_path).unwrap().modified().unwrap();
        fs::write(&log_path, &log_v2).unwrap();
        File::options()
            .write(true)
            .open(&log_path)
            .unwrap()
            .set_times(fs::FileTimes::new().set_modified(log_mtime))
            .unwrap();
        let fp_log_edited = match SourceFingerprint::check_devin_cli_log_path(
            &log_path,
            Some(&fp_large),
        )
        .unwrap()
        {
            FingerprintStatus::Changed(fp) => fp,
            FingerprintStatus::Unchanged => {
                panic!("unsampled in-place log.jsonl edit must invalidate exact fingerprint")
            }
        };
        assert_eq!(fp_log_edited.size, fp_large.size);
        assert_eq!(fp_log_edited.modified_ns, fp_large.modified_ns);
        assert_eq!(fp_log_edited.sample_hashes, fp_large.sample_hashes);
        assert_ne!(fp_log_edited.content_hash, fp_large.content_hash);

        // Rewrite meta.json in place while preserving mtime.
        let meta_mtime = fs::metadata(&meta_path).unwrap().modified().unwrap();
        fs::write(&meta_path, &meta_v2).unwrap();
        File::options()
            .write(true)
            .open(&meta_path)
            .unwrap()
            .set_times(fs::FileTimes::new().set_modified(meta_mtime))
            .unwrap();
        let fp_meta_edited =
            match SourceFingerprint::check_devin_cli_log_path(&log_path, Some(&fp_log_edited))
                .unwrap()
            {
                FingerprintStatus::Changed(fp) => fp,
                FingerprintStatus::Unchanged => {
                    panic!("unsampled in-place meta.json edit must invalidate exact fingerprint")
                }
            };
        assert_eq!(
            fp_meta_edited.related_files[0].size,
            fp_log_edited.related_files[0].size
        );
        assert_eq!(
            fp_meta_edited.related_files[0].modified_ns,
            fp_log_edited.related_files[0].modified_ns
        );
        assert_eq!(
            fp_meta_edited.related_files[0].sample_hashes,
            fp_log_edited.related_files[0].sample_hashes
        );
        assert_ne!(
            fp_meta_edited.related_files[0].content_hash,
            fp_log_edited.related_files[0].content_hash
        );

        // Removing meta.json invalidates back.
        fs::remove_file(&meta_path).unwrap();
        assert!(matches!(
            SourceFingerprint::check_devin_cli_log_path(&log_path, Some(&fp_meta_edited)),
            Some(FingerprintStatus::Changed(_))
        ));
    }

    #[test]
    fn test_devin_desktop_sqlite_fingerprint_watches_wal_and_cli_meta_digest() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("desktop.db");
        let wal_path = dir.path().join("desktop.db-wal");
        let meta_path = dir.path().join("sessions/sess-1/meta.json");
        fs::create_dir_all(meta_path.parent().unwrap()).unwrap();
        fs::write(&db_path, b"sqlite-placeholder").unwrap();
        fs::write(
            &meta_path,
            r#"{"id":"sess-1","title":"Task A","model":"gpt-5"}"#,
        )
        .unwrap();

        let lookup_paths = vec![meta_path.clone()];
        let fp_initial = match SourceFingerprint::check_devin_desktop_path_samples_only(
            &db_path,
            &lookup_paths,
            None,
        )
        .unwrap()
        {
            FingerprintStatus::Changed(fp) => fp,
            FingerprintStatus::Unchanged => panic!("initial check must report Changed"),
        };
        assert_eq!(
            SourceFingerprint::check_devin_desktop_path_samples_only(
                &db_path,
                &lookup_paths,
                Some(&fp_initial),
            ),
            Some(FingerprintStatus::Unchanged)
        );

        // Appending/creating Desktop DB `-wal` invalidates even with DB untouched.
        fs::write(&wal_path, b"wal-frame-1").unwrap();
        let fp_wal = match SourceFingerprint::check_devin_desktop_path_samples_only(
            &db_path,
            &lookup_paths,
            Some(&fp_initial),
        )
        .unwrap()
        {
            FingerprintStatus::Changed(fp) => fp,
            FingerprintStatus::Unchanged => panic!("creating Desktop -wal must invalidate cache"),
        };
        assert_eq!(
            SourceFingerprint::check_devin_desktop_path_samples_only(
                &db_path,
                &lookup_paths,
                Some(&fp_wal),
            ),
            Some(FingerprintStatus::Unchanged)
        );

        // Editing CLI meta.json invalidates the virtual `devin-cli-metas` digest.
        fs::write(
            &meta_path,
            r#"{"id":"sess-1","title":"Task A","model":"claude-opus-4-6"}"#,
        )
        .unwrap();
        let fp_meta_edited = match SourceFingerprint::check_devin_desktop_path_samples_only(
            &db_path,
            &lookup_paths,
            Some(&fp_wal),
        )
        .unwrap()
        {
            FingerprintStatus::Changed(fp) => fp,
            FingerprintStatus::Unchanged => panic!("editing CLI meta.json must invalidate cache"),
        };

        // Transitioning to empty lookup paths invalidates too.
        assert!(matches!(
            SourceFingerprint::check_devin_desktop_path_samples_only(
                &db_path,
                &[],
                Some(&fp_meta_edited),
            ),
            Some(FingerprintStatus::Changed(_))
        ));
    }

    #[test]
    fn test_codex_parser_version_invalidates_v11_entries() {
        // v6->v7 splits `reasoning_output_tokens` out of the Codex output
        // bucket, v7->v8 retags rollouts OpenClaw originated as openclaw, and
        // v8->v9 buckets agent attribution into "Codex" / "Codex Subagent" /
        // "Codex Guardian" / "Codex Headless" instead of the per-thread random
        // nickname; v9->v10 retains service_tier for Fast mode pricing,
        // v10->v11 resets duration anchors at standalone task_started events.
        // v11->v13 retains source completeness and gateway activity for empty
        // results, v13->v14 decodes compressed archives (.jsonl.zst),
        // v14->v15 stabilizes fallback-timestamp dedup across rollout copies,
        // v15->v16 counts usage records no token_count confirms, v16->v17
        // skips oversized records while preserving later usage, v17->v18
        // settles pending usage when terminal events end a turn, and
        // v18->v19 re-attributes OpenCodex combo traffic to the observed
        // physical model so cached rows cannot keep the virtual selector, and
        // v19->v20 exempts `codex review` parent rollouts from missing usage.
        // v20->v21 keeps confirmed response IDs for local Magpie attribution.
        // Each bump is what stops an existing cache from replaying the old
        // rows, so it has to be asserted rather than assumed.
        // v21->v22 reparses headless captures with recorded attribution hints.
        assert_eq!(parser_version(ClientId::Codex), 22);
        assert_eq!(parser_version(ClientId::Claude), 2);
    }

    #[test]
    #[serial_test::serial]
    fn codex_reparses_v21_headless_cache_with_attribution_hints() {
        let home = TempDir::new().unwrap();
        let _env = sandbox_cache_env(home.path());
        let capture = home
            .path()
            .join(".config/tokscale/headless/codex/capture.jsonl");
        fs::create_dir_all(capture.parent().unwrap()).unwrap();
        fs::write(
            &capture,
            concat!(
                r#"{"type":"tokscale_headless_hints","model":"muse-glimmer-1.5:latest","model_provider":"ollama"}"#, "
",
                r#"{"type":"thread.started","thread_id":"00000000-0000-0000-0000-000000000105"}"#, "
",
                r#"{"type":"turn.completed","usage":{"input_tokens":100,"cached_input_tokens":20,"output_tokens":5}}"#, "
",
            ),
        )
        .unwrap();
        let old_identity = CacheIdentity::for_client_at_version(ClientId::Codex, 21);
        let fingerprint = SourceFingerprint::from_path(&capture).unwrap();
        let stale_message = UnifiedMessage::new(
            "codex",
            "unknown",
            "openai",
            "00000000-0000-0000-0000-000000000105",
            1_775_100_000_000,
            TokenBreakdown {
                input: 80,
                cache_read: 20,
                output: 5,
                ..Default::default()
            },
            0.0,
        );
        let shard = cache_shard_path(old_identity, &capture);
        ensure_cache_dir(shard.parent().unwrap()).unwrap();
        write_shard_with_limit(
            &shard,
            old_identity,
            &[CachedSourceEntry::new(
                old_identity,
                &capture,
                fingerprint.clone(),
                vec![stale_message],
                Vec::new(),
                Some(CodexIncrementalCache {
                    state: CodexParseState::default(),
                    consumed_offset: fingerprint.size,
                    ends_with_newline: true,
                    prefix_hash: fingerprint.content_hash,
                }),
            )],
            MAX_CACHE_SHARD_BYTES,
        )
        .unwrap();

        let scan = || {
            crate::parse_all_messages_with_pricing_with_env_strategy(
                home.path().to_str().unwrap(),
                &["codex".into()],
                None,
                false,
                &crate::scanner::ScannerSettings::default(),
            )
        };
        let rebuilt = scan();
        assert_eq!(rebuilt.len(), 1);
        assert_eq!(rebuilt[0].model_id, "muse-glimmer-1.5:latest");
        assert_eq!(rebuilt[0].provider_id, "ollama");
        assert_eq!(
            (
                rebuilt[0].tokens.input,
                rebuilt[0].tokens.cache_read,
                rebuilt[0].tokens.output
            ),
            (80, 20, 5)
        );
        assert_eq!(scan(), rebuilt);
    }

    #[test]
    #[serial_test::serial]
    fn copilot_rebuilds_unscoped_fallback_keys_in_unchanged_v9_sources() {
        let home = TempDir::new().unwrap();
        let _env = sandbox_cache_env(home.path());
        let otel = home.path().join(".copilot/otel");
        fs::create_dir_all(&otel).unwrap();
        let identity = CacheIdentity::for_client(ClientId::Copilot);
        let predecessor = CacheIdentity {
            namespace: identity.namespace,
            parser_version: 9,
        };
        let paths = [otel.join("a.jsonl"), otel.join("b.jsonl")];
        let mut shards: HashMap<_, Vec<_>> = HashMap::new();
        for path in &paths {
            fs::write(path, r#"{"type":"span","name":"chat gpt-4o","startTime":[1775934260,0],"attributes":{"gen_ai.operation.name":"chat","gen_ai.response.model":"gpt-4o","gen_ai.conversation.id":"session","gen_ai.usage.input_tokens":10}}"#).unwrap();
            let fingerprint = SourceFingerprint::from_path(path).unwrap();
            let mut legacy = crate::sessions::copilot::parse_copilot_file(path);
            assert_eq!(legacy.len(), 1);
            legacy[0].dedup_key = Some("span:session:1775934260000:0".to_string());
            let entry =
                CachedSourceEntry::new(predecessor, path, fingerprint, legacy, Vec::new(), None);
            shards
                .entry(cache_shard_path(identity, path))
                .or_default()
                .push(entry);
        }
        for (shard, entries) in shards {
            ensure_cache_dir(shard.parent().unwrap()).unwrap();
            write_shard_with_limit(&shard, predecessor, &entries, MAX_CACHE_SHARD_BYTES).unwrap();
        }
        let scan = || {
            crate::parse_all_messages_with_pricing_with_env_strategy(
                home.path().to_str().unwrap(),
                &["copilot".to_string()],
                None,
                false,
                &crate::scanner::ScannerSettings::default(),
            )
        };
        let rebuilt = scan();
        assert_eq!(rebuilt.len(), 2);
        assert_ne!(rebuilt[0].dedup_key, rebuilt[1].dedup_key);
        let cache = SourceMessageCache::load();
        for path in &paths {
            let entry = cache.get(identity, path).unwrap();
            assert_eq!(entry.parser_version, identity.parser_version);
            assert!(entry.messages[0]
                .dedup_key
                .as_ref()
                .unwrap()
                .starts_with("file:"));
            assert!(matches!(
                SourceFingerprint::check_path_samples_only(path, Some(&entry.fingerprint)),
                Some(FingerprintStatus::Unchanged)
            ));
        }
        assert_eq!(scan(), rebuilt);
    }

    #[test]
    #[serial_test::serial]
    fn copilot_rebuilds_span_only_keys_in_unchanged_v10_sources() {
        for operation in ["chat", "invoke_agent"] {
            let home = TempDir::new().unwrap();
            let _env = sandbox_cache_env(home.path());
            let otel = home.path().join(".copilot/otel");
            fs::create_dir_all(&otel).unwrap();
            let identity = CacheIdentity::for_client(ClientId::Copilot);
            let predecessor = CacheIdentity {
                namespace: identity.namespace,
                parser_version: 10,
            };
            let paths = [otel.join("a.jsonl"), otel.join("b.jsonl")];
            let mut shards: HashMap<_, Vec<_>> = HashMap::new();
            for (path, input) in paths.iter().zip([100, 200]) {
                let record = serde_json::json!({
                    "type": "span", "spanId": "same-span", "name": operation,
                    "startTime": [1775934260i64, 0],
                    "attributes": {"gen_ai.operation.name": operation, "gen_ai.response.model": "gpt-4o",
                        "gen_ai.conversation.id": "session", "gen_ai.usage.input_tokens": input}
                });
                fs::write(path, record.to_string()).unwrap();
                let fingerprint = SourceFingerprint::from_path(path).unwrap();
                let mut legacy = crate::sessions::copilot::parse_copilot_file(path);
                assert_eq!(legacy.len(), 1);
                legacy[0].dedup_key = Some("span:session:same-span".to_string());
                let entry = CachedSourceEntry::new(
                    predecessor,
                    path,
                    fingerprint,
                    legacy,
                    Vec::new(),
                    None,
                );
                shards
                    .entry(cache_shard_path(identity, path))
                    .or_default()
                    .push(entry);
            }
            for (shard, entries) in shards {
                ensure_cache_dir(shard.parent().unwrap()).unwrap();
                write_shard_with_limit(&shard, predecessor, &entries, MAX_CACHE_SHARD_BYTES)
                    .unwrap();
            }
            let scan = || {
                crate::parse_all_messages_with_pricing_with_env_strategy(
                    home.path().to_str().unwrap(),
                    &["copilot".to_string()],
                    None,
                    false,
                    &crate::scanner::ScannerSettings::default(),
                )
            };
            let rebuilt = scan();
            assert_eq!(rebuilt.len(), 2, "{operation}");
            assert_eq!(
                rebuilt.iter().map(|m| m.tokens.input).sum::<i64>(),
                300,
                "{operation}"
            );
            assert_ne!(rebuilt[0].dedup_key, rebuilt[1].dedup_key);
            let cache = SourceMessageCache::load();
            for path in &paths {
                let entry = cache.get(identity, path).unwrap();
                assert_eq!(entry.parser_version, identity.parser_version);
                assert!(entry.messages[0]
                    .dedup_key
                    .as_ref()
                    .unwrap()
                    .starts_with("file:"));
                assert!(matches!(
                    SourceFingerprint::check_path_samples_only(path, Some(&entry.fingerprint)),
                    Some(FingerprintStatus::Unchanged)
                ));
            }
            assert_eq!(scan(), rebuilt, "{operation}");
        }
    }

    #[test]
    fn copilot_provenance_does_not_change_generic_message_wire_bytes() {
        use crate::sessions::copilot::{ContextOrigin, CopilotContextProvenance};
        let mut message = UnifiedMessage::new_with_dedup(
            "claude",
            "model",
            "provider",
            "session",
            0,
            crate::TokenBreakdown::default(),
            0.0,
            None,
        );
        let before = bincode::options().serialize(&message).unwrap();
        message.copilot_context = Some(CopilotContextProvenance {
            model: ContextOrigin::Missing,
            session: ContextOrigin::Trace,
            agent: ContextOrigin::Record,
            workspace: None,
        });
        assert_eq!(bincode::options().serialize(&message).unwrap(), before);
        let restored: UnifiedMessage = bincode::options().deserialize(&before).unwrap();
        assert!(restored.copilot_context.is_none());
    }

    #[test]
    fn gemini_stats_request_scope_survives_source_cache_and_report_conversion() {
        let dir = TempDir::new().unwrap();
        let source = dir.path().join("session.jsonl");
        let transcript = r#"{"type":"gemini","model":"gemini-3.1-pro-preview","tokens":{"input":250000,"output":5000}}
{"type":"result","stats":{"models":{"gemini-3.1-pro-preview":{"input_tokens":250000,"output_tokens":5000}}}}"#;
        fs::write(&source, transcript).unwrap();
        let shard = dir.path().join("shard.bin");
        let identity = CacheIdentity::for_client(ClientId::Gemini);
        let entry = CachedSourceEntry::new(
            identity,
            &source,
            SourceFingerprint::from_path(&source).unwrap(),
            crate::sessions::gemini::parse_gemini_file(&source),
            Vec::new(),
            None,
        );
        write_shard_with_limit(
            &shard,
            identity,
            std::slice::from_ref(&entry),
            MAX_CACHE_SHARD_BYTES,
        )
        .unwrap();
        let ShardReadStatus::Loaded(restored) = read_shard(&shard, identity) else {
            panic!("expected cached Gemini messages");
        };
        let messages = &restored[0].messages;
        assert_eq!(messages.len(), 2);
        for (message, expected_aggregate) in messages.iter().zip([false, true]) {
            assert_eq!(
                message.pricing_context().multi_call_aggregate,
                expected_aggregate,
                "cache lost request scope"
            );
            let report_row = crate::unified_to_parsed(message);
            let report_message = crate::parsed_to_unified(&report_row, 0.0);
            assert_eq!(
                report_message.pricing_context().multi_call_aggregate,
                expected_aggregate,
                "report lost request scope"
            );
        }

        // Gemini caches written before this fix contain indistinguishable chat and stats rows.
        let old = CachedShardEnvelope {
            format_version: CACHE_FORMAT_VERSION,
            parser_namespace: identity.namespace.into(),
            parser_version: 1,
            payload: bincode::options().serialize(&vec![entry]).unwrap(),
        };
        fs::write(&shard, bincode::options().serialize(&old).unwrap()).unwrap();
        assert!(matches!(
            read_shard(&shard, identity),
            ShardReadStatus::Stale
        ));
    }

    #[test]
    fn codex_response_cache_rejects_misaligned_ids_and_legacy_messages() {
        let dir = TempDir::new().unwrap();
        let source = dir.path().join("source.jsonl");
        fs::write(&source, "{}").unwrap();
        let path = dir.path().join("shard.bin");
        let identity = CacheIdentity::for_client(ClientId::Codex);
        let entry = test_entry(identity, &source, "session");
        let mut envelope = CachedShardEnvelope {
            format_version: CODEX_CACHE_FORMAT_VERSION,
            parser_namespace: identity.namespace.to_owned(),
            parser_version: identity.parser_version,
            payload: bincode::options()
                .serialize(&vec![(&entry, Vec::<Option<String>>::new())])
                .unwrap(),
        };
        fs::write(&path, bincode::options().serialize(&envelope).unwrap()).unwrap();
        assert!(matches!(
            read_shard(&path, identity),
            ShardReadStatus::Invalid(_)
        ));
        envelope.payload = bincode::options().serialize(&vec![entry]).unwrap();
        envelope.format_version = CACHE_FORMAT_VERSION;
        for version in [20, identity.parser_version] {
            envelope.parser_version = version;
            fs::write(&path, bincode::options().serialize(&envelope).unwrap()).unwrap();
            assert!(matches!(
                read_shard(&path, identity),
                ShardReadStatus::Stale
            ));
        }
    }

    #[test]
    fn copilot_context_cache_round_trip_and_legacy_rejection() {
        use crate::sessions::copilot::{
            ContextOrigin, CopilotContextProvenance, CopilotRequestEvidence,
        };
        let dir = TempDir::new().unwrap();
        let source = dir.path().join("source.jsonl");
        fs::write(&source, "{}").unwrap();
        let path = dir.path().join("shard.bin");
        let identity = CacheIdentity::for_client(ClientId::Copilot);
        let mut entry = test_entry(identity, &source, "context-session");
        entry.messages[0].copilot_context = Some(CopilotContextProvenance {
            model: ContextOrigin::Missing,
            session: ContextOrigin::Trace,
            agent: ContextOrigin::Record,
            workspace: None,
        });
        entry.messages[0].billing_identity = crate::sessions::BillingIdentity::from_explicit(
            Some("private-gateway"),
            crate::sessions::BillingIdentityOrigin::ExplicitRecord,
        );
        entry.messages[0].cache_hit_rate_incomplete = true;
        entry.messages[0].copilot_request = Some(CopilotRequestEvidence {
            id: Some("request-id".into()),
            completed_at: Some(1_765_000_000_000),
        });
        entry.messages[0].pricing_model_id = Some("raw-model".into());
        entry.messages[0].estimate_status = crate::sessions::EstimateStatus::CurrentEstimate;
        write_shard_with_limit(&path, identity, &[entry.clone()], MAX_CACHE_SHARD_BYTES).unwrap();
        let ShardReadStatus::Loaded(restored) = read_shard(&path, identity) else {
            panic!("expected Copilot envelope");
        };
        assert_eq!(restored[0].messages, entry.messages);

        // A real pre-provenance payload has the unchanged generic entry layout.
        // It must be rejected, even if a header accidentally claims parser v12.
        for version in [11, identity.parser_version] {
            let envelope = CachedShardEnvelope {
                format_version: CACHE_FORMAT_VERSION,
                parser_namespace: identity.namespace.to_string(),
                parser_version: version,
                payload: bincode::options().serialize(&vec![entry.clone()]).unwrap(),
            };
            fs::write(&path, bincode::options().serialize(&envelope).unwrap()).unwrap();
            assert!(matches!(
                read_shard(&path, identity),
                ShardReadStatus::Stale
            ));
        }
        // The released Copilot v12 payload predates billing fields. Reject it
        // by version before attempting positional decode, leaving its bytes
        // untouched so the source can be reparsed on this upgrade.
        let legacy = LegacyCachedSourceEntryV10::<LegacyCodexIncrementalV15> {
            parser_namespace: entry.parser_namespace.clone(),
            parser_version: entry.parser_version,
            path: entry.path.clone(),
            fingerprint: entry.fingerprint.clone(),
            messages: entry.messages.clone().into_iter().map(Into::into).collect(),
            fallback_timestamp_indices: entry.fallback_timestamp_indices.clone(),
            codex_incremental: None,
            prime_accounting: None,
            opencode_incremental: None,
        };
        let envelope = CachedShardEnvelope {
            format_version: 12,
            parser_namespace: identity.namespace.to_string(),
            parser_version: identity.parser_version,
            payload: bincode::options()
                .serialize(&vec![(legacy, vec![entry.messages[0].copilot_context])])
                .unwrap(),
        };
        let legacy_bytes = bincode::options().serialize(&envelope).unwrap();
        fs::write(&path, &legacy_bytes).unwrap();
        assert!(matches!(
            read_shard(&path, identity),
            ShardReadStatus::Stale
        ));
        assert_eq!(fs::read(&path).unwrap(), legacy_bytes);

        // The v13 sidecar carries context without cache coverage.
        let envelope = CachedShardEnvelope {
            format_version: 13,
            parser_namespace: identity.namespace.to_string(),
            parser_version: 13,
            payload: bincode::options()
                .serialize(&vec![(&entry, vec![entry.messages[0].copilot_context])])
                .unwrap(),
        };
        fs::write(&path, bincode::options().serialize(&envelope).unwrap()).unwrap();
        assert!(matches!(
            read_shard(&path, identity),
            ShardReadStatus::Stale
        ));

        // A mismatched parallel vector must never pair context with wrong rows.
        let envelope = CachedShardEnvelope {
            format_version: COPILOT_CACHE_FORMAT_VERSION,
            parser_namespace: identity.namespace.to_string(),
            parser_version: identity.parser_version,
            payload: bincode::options()
                .serialize(&vec![(
                    entry,
                    Vec::<(
                        Option<CopilotContextProvenance>,
                        bool,
                        Option<CopilotRequestEvidence>,
                    )>::new(),
                )])
                .unwrap(),
        };
        fs::write(&path, bincode::options().serialize(&envelope).unwrap()).unwrap();
        assert!(matches!(
            read_shard(&path, identity),
            ShardReadStatus::Invalid(_)
        ));
    }

    #[test]
    fn test_copilot_parser_version_invalidates_pre_coverage_entries() {
        assert_eq!(parser_version(ClientId::Copilot), 17);
    }

    #[test]
    #[serial_test::serial]
    fn copilot_v12_shards_are_reparsed_with_workspace_attribution() {
        let home = TempDir::new().unwrap();
        let _env = sandbox_cache_env(home.path());
        let otel = home.path().join(".copilot/otel");
        fs::create_dir_all(&otel).unwrap();
        let source = otel.join("copilot.jsonl");
        fs::write(
            &source,
            r#"{"type":"span","traceId":"trace-workspace","spanId":"span-workspace","name":"chat gpt-4o","startTime":[1775934260,0],"resource":{"_rawAttributes":[["cwd","/workspaces/repo"]]},"attributes":{"gen_ai.operation.name":"chat","gen_ai.response.model":"gpt-4o","gen_ai.conversation.id":"session","gen_ai.usage.input_tokens":10}}"#,
        )
        .unwrap();
        let identity = CacheIdentity::for_client(ClientId::Copilot);
        let predecessor = CacheIdentity {
            namespace: identity.namespace,
            parser_version: 12,
        };
        let fingerprint = SourceFingerprint::from_path(&source).unwrap();
        let mut legacy = crate::sessions::copilot::parse_copilot_file(&source);
        assert_eq!(legacy.len(), 1);
        legacy[0].set_workspace(None::<String>, None::<String>);
        let entry = CachedSourceEntry::new(
            predecessor,
            &source,
            fingerprint.clone(),
            legacy,
            Vec::new(),
            None,
        );
        let shard = cache_shard_path(identity, &source);
        ensure_cache_dir(shard.parent().unwrap()).unwrap();
        write_shard_with_limit(&shard, predecessor, &[entry], MAX_CACHE_SHARD_BYTES).unwrap();

        let messages = crate::parse_all_messages_with_pricing_with_env_strategy(
            home.path().to_str().unwrap(),
            &["copilot".to_string()],
            None,
            false,
            &crate::scanner::ScannerSettings::default(),
        );
        assert_eq!(messages.len(), 1);
        assert_eq!(
            messages[0].workspace_key.as_deref(),
            Some("/workspaces/repo")
        );
        assert_eq!(
            SourceFingerprint::from_path(&source).unwrap(),
            fingerprint,
            "parser-version invalidation must not require a source rewrite"
        );
        let rebuilt = SourceMessageCache::load();
        let rebuilt = rebuilt.get(identity, &source).unwrap();
        assert_eq!(rebuilt.parser_version, identity.parser_version);
        assert_eq!(
            rebuilt.messages[0].workspace_key.as_deref(),
            Some("/workspaces/repo")
        );
    }

    #[test]
    fn test_duration_anchor_audit_remaining_parsers_bumps_versions() {
        // Follow-up to #890: junie, jcode, devin-cli, zcode, and
        // opencodereview were re-anchored to start-anchored duration
        // timestamps; their cache-invalidating parser versions must bump so
        // stale end-anchored-timestamp cache entries are not reused.
        //
        // Second-round review found gaps in that first pass: zcode's
        // NULL-`started_at` fallback stayed end-anchored and its
        // `is_turn_start` marking didn't follow the new start-anchored
        // timestamps, and kiro's structured messages.jsonl turns stayed
        // end-anchored when the prompt timestamp was missing. Both bump
        // again here so those stale (start-anchored-but-still-wrong) v2/v1
        // cache entries are also invalidated.
        assert_eq!(parser_version(ClientId::Junie), 3);
        assert_eq!(parser_version(ClientId::Jcode), 8);
        assert_eq!(parser_version(ClientId::DevinCli), 8);
        assert_eq!(parser_version(ClientId::Zcode), 3);
        assert_eq!(parser_version(ClientId::OpenCodeReview), 3);
        assert_eq!(parser_version(ClientId::Kiro), 8);
    }

    #[test]
    fn test_kimi_parser_version_invalidates_v6_entries() {
        assert_eq!(parser_version(ClientId::Kimi), 7);
    }

    #[test]
    fn test_qwen_parser_version_invalidates_v2_entries() {
        assert_eq!(parser_version(ClientId::Qwen), 3);
    }

    #[test]
    #[serial_test::serial]
    fn test_kimi_current_cache_reused_with_current_workspace_metadata() {
        let cache_home = TempDir::new().unwrap();
        let source_home = TempDir::new().unwrap();
        let _cache_env = sandbox_cache_env(cache_home.path());
        let root = source_home.path().join(".kimi-code");
        let wire_path = root
            .join("sessions")
            .join("workspace")
            .join("session")
            .join("agents")
            .join("main")
            .join("wire.jsonl");
        std::fs::create_dir_all(wire_path.parent().unwrap()).unwrap();
        std::fs::write(
            &wire_path,
            r#"{"type":"usage.record","model":"kimi-code/kimi-for-coding","usage":{"inputOther":100,"output":50,"inputCacheRead":0,"inputCacheCreation":0},"usageScope":"turn","time":1780319377014}"#,
        )
        .unwrap();
        let mut cached_messages = crate::sessions::kimi::parse_kimi_code_file(&wire_path);
        assert_eq!(cached_messages.len(), 1);
        // A full reparse would restore the path-derived session ID, so this
        // marker distinguishes a cache hit from equivalent parsed usage.
        cached_messages[0].session_id = "cache-hit-marker".to_string().into();
        let identity = CacheIdentity::for_client(ClientId::Kimi);
        let fingerprint = SourceFingerprint::from_kimi_path(&wire_path).unwrap();
        let mut cache = SourceMessageCache::default();
        cache.insert(CachedSourceEntry::new(
            identity,
            &wire_path,
            fingerprint,
            cached_messages.clone(),
            Vec::new(),
            None,
        ));
        cache.save_if_dirty();

        for name in ["first", "renamed"] {
            let workspace = format!("/projects/{name}");
            std::fs::write(
                root.join("workspaces.json"),
                serde_json::json!({
                    "version": 1,
                    "workspaces": { "workspace": { "root": workspace, "name": name } }
                })
                .to_string(),
            )
            .unwrap();
            let messages = crate::parse_all_messages_with_pricing_with_env_strategy(
                source_home.path().to_str().unwrap(),
                &["kimi".to_string()],
                None,
                false,
                &crate::scanner::ScannerSettings::default(),
            );
            assert_eq!(messages.len(), 1);
            assert_eq!(messages[0].session_id, "cache-hit-marker");
            assert_eq!(
                messages[0].workspace_key.as_deref(),
                Some(workspace.as_str())
            );
            assert_eq!(messages[0].workspace_label.as_deref(), Some(name));
            assert_eq!(messages[0].tokens, cached_messages[0].tokens);

            let persisted = SourceMessageCache::load();
            let entry = persisted.get(identity, &wire_path).unwrap();
            assert_eq!(entry.messages, cached_messages);
        }
    }

    #[test]
    #[serial_test::serial]
    fn capy_v2_rebuilds_persisted_v1_midnight_undercount() {
        let home = TempDir::new().unwrap();
        let _env = sandbox_cache_env(home.path());
        let capy_dir = PathBuf::from(
            ClientId::Capy
                .data()
                .resolve_path_with_env_strategy(home.path().to_str().unwrap(), false),
        );
        fs::create_dir_all(&capy_dir).unwrap();
        let source = capy_dir.join("usage.json");
        fs::write(
            &source,
            r#"{
                "version": 1,
                "items": [
                    {
                        "start": "2026-10-14T00:00:00Z",
                        "end": "2026-10-14T01:00:00Z",
                        "dimensions": {"userId": "u", "threadId": "t", "itemType": "llm",
                            "model": "openai/gpt-5.5"},
                        "tokens": {"inputTokens": 100, "outputTokens": 10,
                            "cacheReadTokens": 0, "cacheWriteTokens": 0}
                    },
                    {
                        "start": "2026-10-14T00:00:00Z",
                        "end": "2026-10-15T00:00:00Z",
                        "dimensions": {"userId": "u", "threadId": "t", "itemType": "llm",
                            "model": "openai/gpt-5.5"},
                        "tokens": {"inputTokens": 200, "outputTokens": 20,
                            "cacheReadTokens": 0, "cacheWriteTokens": 0}
                    }
                ]
            }"#,
        )
        .unwrap();

        let current = CacheIdentity::for_client(ClientId::Capy);
        assert_eq!(current.parser_version, 2);
        let predecessor = CacheIdentity {
            namespace: current.namespace,
            parser_version: 1,
        };
        let fingerprint = SourceFingerprint::from_path(&source).unwrap();
        let mut undercount = crate::sessions::capy::parse_capy_file(&source);
        assert_eq!(undercount.len(), 2);
        undercount.retain(|message| message.tokens.input == 100);
        assert_eq!(undercount.len(), 1);
        let legacy_entry = CachedSourceEntry::new(
            predecessor,
            &source,
            fingerprint.clone(),
            undercount,
            Vec::new(),
            None,
        );
        let shard = cache_shard_path(current, &source);
        ensure_cache_dir(shard.parent().unwrap()).unwrap();
        write_shard_with_limit(&shard, predecessor, &[legacy_entry], MAX_CACHE_SHARD_BYTES)
            .unwrap();
        assert!(matches!(
            read_shard(&shard, current),
            ShardReadStatus::Stale
        ));

        let scan = || {
            crate::parse_all_messages_with_pricing_with_env_strategy(
                home.path().to_str().unwrap(),
                &["capy".to_string()],
                None,
                false,
                &crate::scanner::ScannerSettings::default(),
            )
        };
        let rebuilt = scan();
        assert_eq!(rebuilt.len(), 2);
        let mut totals: Vec<_> = rebuilt
            .iter()
            .map(|message| (message.tokens.input, message.tokens.output))
            .collect();
        totals.sort_unstable();
        assert_eq!(totals, [(100, 10), (200, 20)]);

        let persisted = SourceMessageCache::load();
        let entry = persisted.get(current, &source).unwrap();
        assert_eq!(entry.parser_version, 2);
        assert!(matches!(
            SourceFingerprint::check_path_samples_only(&source, Some(&entry.fingerprint)),
            Some(FingerprintStatus::Unchanged)
        ));
        assert_eq!(entry.messages.len(), 2);
        assert_eq!(scan(), rebuilt, "the rebuilt v2 entry must be a warm hit");
    }

    #[test]
    #[serial_test::serial]
    fn workbuddy_rebuilds_cached_session_keys_before_deduping_copies() {
        let cache_home = TempDir::new().unwrap();
        let home = TempDir::new().unwrap();
        let _cache_env = sandbox_cache_env(cache_home.path());
        let project = home.path().join(".workbuddy/projects/fixture");
        std::fs::create_dir_all(&project).unwrap();
        let record = |session: &str, event: &str, input: i64| {
            serde_json::json!({
                "id": event,
                "type": "function_call",
                "sessionId": session,
                "timestamp": 1782883200000_i64,
                "providerData": {"messageId": "provider", "requestModelId": "glm-5.2",
                    "rawUsage": {"prompt_tokens": input, "completion_tokens": 5}}
            })
        };
        let source = project.join("original.jsonl");
        std::fs::write(
            &source,
            format!(
                "{}\n{}\n",
                record("original", "event", 10),
                record("original", "overlap", 20)
            ),
        )
        .unwrap();
        std::fs::write(
            project.join("copy.jsonl"),
            record("copy", "event", 10).to_string(),
        )
        .unwrap();

        let current = CacheIdentity::for_client(ClientId::WorkBuddy);
        let shard = cache_shard_path(current, &source);
        ensure_cache_dir(shard.parent().unwrap()).unwrap();
        let parsed = crate::sessions::workbuddy::parse_workbuddy_file(&source);
        assert_eq!(parsed.len(), 1);
        for (parser_version, stale_key) in [
            (3, "workbuddy:original:provider"),
            (
                4,
                "workbuddy-copy:1782883200000:\"provider\":\"overlap\"\0workbuddy:original:provider",
            ),
        ] {
            let old = CacheIdentity {
                parser_version,
                ..current
            };
            let mut stale = parsed.clone();
            stale[0].dedup_key = Some(stale_key.to_string());
            let entry = CachedSourceEntry::new(
                old,
                &source,
                SourceFingerprint::from_path(&source).unwrap(),
                stale,
                Vec::new(),
                None,
            );
            write_shard_with_limit(&shard, old, &[entry], MAX_CACHE_SHARD_BYTES).unwrap();

            for _ in 0..2 {
                let messages = crate::parse_all_messages_with_pricing_with_env_strategy(
                    home.path().to_str().unwrap(),
                    &["workbuddy".to_string()],
                    None,
                    false,
                    &crate::scanner::ScannerSettings::default(),
                );
                assert_eq!(messages.len(), 1, "stale cache version {parser_version}");
                assert_eq!(messages[0].tokens.total(), 25);
            }
            let cache = SourceMessageCache::load();
            let rebuilt = cache.get(current, &source).unwrap();
            assert_eq!(rebuilt.parser_version, current.parser_version);
            assert_eq!(rebuilt.messages[0].dedup_key, parsed[0].dedup_key);
        }
    }

    /// Successive parser changes each need their own version. #1285 took v2
    /// for the compressed-archive decode. #1278 then needed v3, not a reuse of
    /// 2: a warm v2 cache carries neither the dedup keys nor the reasoning
    /// split, so reusing 2 would have left every reader who already scanned
    /// under #1285 unmigrated. #1293 needs v4 for the same reason one step
    /// on: dropping checkpoint snapshots from discovery cannot reach the
    /// source cache, so only the version can retire TUI aggregates that
    /// still include them. #1299 needs v5: the doctor's `archive-tier.`
    /// import archives never change on disk, so a v4 entry that named their
    /// sessions by the archived spelling is served warm forever. #1298 needs
    /// v6 because legacy CLI-auth Codex rollout bytes were cached as empty
    /// OpenClaw transcripts before their path classification changed.
    /// v7 retires SQLite scans that omitted compressed transcript rows.
    #[test]
    fn test_openclaw_parser_version_invalidates_pre_title_entries() {
        assert_eq!(parser_version(ClientId::OpenClaw), 10);
    }

    #[test]
    fn test_lossy_jsonl_parser_versions_invalidate_v3_entries() {
        assert_eq!(parser_version(ClientId::PrimeAgent), 9);
        assert_eq!(parser_version(ClientId::Reasonix), 4);
    }

    #[test]
    #[serial_test::serial]
    fn pi_duration_parser_versions_reject_unchanged_untimed_shards() {
        let temp_home = TempDir::new().unwrap();
        let _cache_env = sandbox_cache_env(temp_home.path());
        let source = write_temp_file(
            b"{\"type\":\"session\",\"id\":\"timed\"}\n{\"type\":\"message\",\"message\":{\"role\":\"assistant\",\"model\":\"gpt-5\",\"durationMs\":2500,\"usage\":{\"output\":50}}}\n",
        );
        let fingerprint = SourceFingerprint::from_path(source.path()).unwrap();
        for (client, previous_version) in [
            (ClientId::Pi, 5),
            (ClientId::Kimchi, 4),
            (ClientId::Omp, 4),
            (ClientId::Senpi, 4),
            (ClientId::PrimeAgent, 6),
        ] {
            let current = CacheIdentity::for_client(client);
            let expected_diff = match client {
                ClientId::Pi => 7,
                ClientId::Senpi => 6,
                ClientId::Omp => 5,
                _ => 3,
            };
            assert_eq!(
                current.parser_version,
                previous_version + expected_diff,
                "{client:?}"
            );
            let previous = CacheIdentity {
                namespace: current.namespace,
                parser_version: previous_version,
            };
            let shard = cache_shard_path(current, source.path());
            ensure_cache_dir(shard.parent().unwrap()).unwrap();
            write_shard_with_limit(
                &shard,
                previous,
                &[test_entry(previous, source.path(), "untimed")],
                MAX_CACHE_SHARD_BYTES,
            )
            .unwrap();
            assert!(SourceMessageCache::load()
                .get(current, source.path())
                .is_none());
            assert_eq!(
                SourceFingerprint::from_path(source.path()).unwrap(),
                fingerprint
            );
        }
    }

    #[test]
    #[serial_test::serial]
    fn pi_standalone_usage_parser_versions_reject_pre_merge_shards() {
        let temp_home = TempDir::new().unwrap();
        let _cache_env = sandbox_cache_env(temp_home.path());
        let source = write_temp_file(
            b"{\"type\":\"session\",\"id\":\"background\"}\n{\"type\":\"usage\",\"id\":\"warm-1\",\"kind\":\"cache_warm\",\"provider\":\"anthropic\",\"model\":\"claude-sonnet-4-5\",\"usage\":{\"cacheRead\":100}}\n",
        );
        let fingerprint = SourceFingerprint::from_path(source.path()).unwrap();
        for (client, pre_merge_version) in [
            (ClientId::Pi, 7),
            (ClientId::Kimchi, 6),
            (ClientId::Omp, 6),
            (ClientId::Senpi, 6),
            (ClientId::PrimeAgent, 8),
        ] {
            let current = CacheIdentity::for_client(client);
            let expected_diff = match client {
                ClientId::Pi => 5,
                ClientId::Senpi => 4,
                ClientId::Omp => 3,
                _ => 1,
            };
            assert_eq!(
                current.parser_version,
                pre_merge_version + expected_diff,
                "{client:?}"
            );
            let previous = CacheIdentity {
                namespace: current.namespace,
                parser_version: pre_merge_version,
            };
            let shard = cache_shard_path(current, source.path());
            ensure_cache_dir(shard.parent().unwrap()).unwrap();
            write_shard_with_limit(
                &shard,
                previous,
                &[test_entry(previous, source.path(), "pre-merge")],
                MAX_CACHE_SHARD_BYTES,
            )
            .unwrap();
            assert!(SourceMessageCache::load()
                .get(current, source.path())
                .is_none());
            assert_eq!(
                SourceFingerprint::from_path(source.path()).unwrap(),
                fingerprint
            );
        }
    }

    #[test]
    #[serial_test::serial]
    fn pi_request_start_parser_versions_reject_completion_anchored_shards() {
        let temp_home = TempDir::new().unwrap();
        let _cache_env = sandbox_cache_env(temp_home.path());
        let source = write_temp_file(
            b"{\"type\":\"session\",\"id\":\"timed\"}\n{\"type\":\"message\",\"timestamp\":\"2026-10-10T06:44:18.931Z\",\"message\":{\"role\":\"assistant\",\"model\":\"gpt-5\",\"timestamp\":1791614655931,\"durationMs\":2500,\"usage\":{\"output\":50}}}\n",
        );
        let fingerprint = SourceFingerprint::from_path(source.path()).unwrap();
        for (client, completion_anchored_version) in [
            (ClientId::Pi, 6),
            (ClientId::Kimchi, 5),
            (ClientId::Omp, 5),
            (ClientId::Senpi, 5),
            (ClientId::PrimeAgent, 7),
        ] {
            let current = CacheIdentity::for_client(client);
            let expected_diff = match client {
                ClientId::Pi => 6,
                ClientId::Senpi => 5,
                ClientId::Omp => 4,
                _ => 2,
            };
            assert_eq!(
                current.parser_version,
                completion_anchored_version + expected_diff,
                "{client:?}"
            );
            let completion_anchored = CacheIdentity {
                namespace: current.namespace,
                parser_version: completion_anchored_version,
            };
            let shard = cache_shard_path(current, source.path());
            ensure_cache_dir(shard.parent().unwrap()).unwrap();
            write_shard_with_limit(
                &shard,
                completion_anchored,
                &[test_entry(
                    completion_anchored,
                    source.path(),
                    "completion-anchored",
                )],
                MAX_CACHE_SHARD_BYTES,
            )
            .unwrap();
            assert!(SourceMessageCache::load()
                .get(current, source.path())
                .is_none());
            assert_eq!(
                SourceFingerprint::from_path(source.path()).unwrap(),
                fingerprint
            );
        }
    }

    #[test]
    #[serial_test::serial]
    fn omp_parser_version_invalidates_pre_stop_reason_shards() {
        let temp_home = TempDir::new().unwrap();
        let _cache_env = sandbox_cache_env(temp_home.path());
        let source = write_temp_file(
            b"{\"type\":\"session\",\"version\":3,\"id\":\"omp-1\",\"cwd\":\"/work\"}\n{\"type\":\"message\",\"id\":\"m1\",\"message\":{\"role\":\"assistant\",\"model\":\"gpt-5\",\"usage\":{\"input\":100,\"output\":50}}}\n",
        );
        let fingerprint = SourceFingerprint::from_path(source.path()).unwrap();
        let current = CacheIdentity::for_client(ClientId::Omp);
        assert_eq!(current.parser_version, 9);
        let previous = CacheIdentity {
            namespace: current.namespace,
            parser_version: 7,
        };
        let shard = cache_shard_path(current, source.path());
        ensure_cache_dir(shard.parent().unwrap()).unwrap();
        write_shard_with_limit(
            &shard,
            previous,
            &[test_entry(previous, source.path(), "pre-stop-reason")],
            MAX_CACHE_SHARD_BYTES,
        )
        .unwrap();
        assert!(SourceMessageCache::load()
            .get(current, source.path())
            .is_none());
        assert_eq!(
            SourceFingerprint::from_path(source.path()).unwrap(),
            fingerprint
        );
    }

    #[test]
    #[serial_test::serial]
    fn prime_and_reasonix_v3_shards_are_rejected_before_changed_bytes_are_parsed() {
        for (client, source_bytes, stale_provider, expected_provider, expected_current_version) in [
            (
                ClientId::PrimeAgent,
                b"{\"type\":\"session\",\"version\":3,\"id\":\"root\",\"cwd\":\"/tmp/project\"}\n{\"type\":\"message\",\"id\":\"valid\",\"message\":{\"role\":\"assistant\",\"provider\":\"anthropic\",\"model\":\"claude-opus-5\",\"usage\":{\"input\":20,\"output\":8}}}\n".as_slice(),
                "stale-prime-v3",
                "anthropic",
                9,
            ),
            (
                ClientId::Reasonix,
                b"{\"ts\":\"2026-08-04T09:10:11Z\",\"model\":\"deepseek/chat\",\"prompt\":100,\"completion\":20,\"total\":120}\n".as_slice(),
                "stale-reasonix-v3",
                "deepseek",
                4,
            ),
        ] {
            let temp_home = TempDir::new().unwrap();
            let _cache_env = sandbox_cache_env(temp_home.path());
            let source = write_temp_file(source_bytes);
            let current_identity = CacheIdentity::for_client(client);
            assert_eq!(current_identity.parser_version, expected_current_version);
            let stale_identity = CacheIdentity {
                namespace: current_identity.namespace,
                parser_version: expected_current_version - 1,
            };
            let fingerprint = SourceFingerprint::from_path(source.path()).unwrap();
            let stale_entry = CachedSourceEntry::new(
                stale_identity,
                source.path(),
                fingerprint.clone(),
                vec![UnifiedMessage::new(
                    current_identity.namespace,
                    "stale-model",
                    stale_provider,
                    "stale-session",
                    1,
                    TokenBreakdown {
                        input: 999,
                        output: 0,
                        cache_read: 0,
                        cache_write: 0,
                        cache_write_1h: 0,
                        reasoning: 0,
                    },
                    0.0,
                )],
                Vec::new(),
                None,
            );
            let stale_path = cache_shard_path(current_identity, source.path());
            ensure_cache_dir(stale_path.parent().unwrap()).unwrap();
            write_shard_with_limit(
                &stale_path,
                stale_identity,
                &[stale_entry],
                MAX_CACHE_SHARD_BYTES,
            )
            .unwrap();

            let mut cache = SourceMessageCache::load();
            assert!(cache.get(current_identity, source.path()).is_none());
            assert_eq!(SourceFingerprint::from_path(source.path()).unwrap(), fingerprint);

            let rebuilt = match client {
                ClientId::PrimeAgent => crate::sessions::prime_agent::parse_prime_agent_file(source.path()),
                ClientId::Reasonix => crate::sessions::reasonix::parse_reasonix_file(source.path()),
                _ => unreachable!(),
            };
            assert_eq!(rebuilt.len(), 1);
            assert_eq!(rebuilt[0].provider_id, expected_provider);
            assert_ne!(rebuilt[0].tokens.input, 999);
            cache.insert(CachedSourceEntry::new(
                current_identity,
                source.path(),
                fingerprint,
                rebuilt.clone(),
                Vec::new(),
                None,
            ));
            cache.save_if_dirty();

            let warm = SourceMessageCache::load();
            let cached = warm.get(current_identity, source.path()).unwrap();
            assert_eq!(cached.parser_version, expected_current_version);
            assert_eq!(cached.messages, rebuilt);
        }
    }

    #[test]
    fn test_hermes_parser_version_invalidates_ambiguous_day_keys() {
        assert_eq!(parser_version(ClientId::Hermes), 5);
    }

    #[test]
    #[serial_test::serial]
    fn hermes_v4_shard_misses_and_is_rebuilt_with_cost_provenance() {
        let cache_home = TempDir::new().unwrap();
        let _cache_env = sandbox_cache_env(cache_home.path());
        let source = write_temp_file(b"unchanged Hermes source");
        let fingerprint = SourceFingerprint::from_path(source.path()).unwrap();
        let current_identity = CacheIdentity::for_client(ClientId::Hermes);
        assert_eq!(current_identity.parser_version, 5);
        let stale_identity = CacheIdentity {
            namespace: current_identity.namespace,
            parser_version: 4,
        };
        let stale_message = UnifiedMessage::new(
            "hermes",
            "glm-5.2",
            "zai",
            "session",
            1_775_100_000_000,
            TokenBreakdown {
                input: 999,
                ..Default::default()
            },
            0.99,
        );
        // Fabricate the shard exactly as a v4-era writer left it: a v4
        // envelope holding v4 entries. Routing a stale-identity entry through
        // the current save pipeline would instead write a current envelope
        // with a mismatched entry, which shard validation rejects as corrupt.
        let stale_entry = CachedSourceEntry::new(
            stale_identity,
            source.path(),
            fingerprint.clone(),
            vec![stale_message],
            Vec::new(),
            None,
        );
        let shard_root = cache_shard_dir().unwrap();
        let stale_shard = shard_path(
            &shard_root,
            &CacheKey::new(stale_identity, source.path()).shard(),
        );
        std::fs::create_dir_all(stale_shard.parent().unwrap()).unwrap();
        write_shard_with_limit(
            &stale_shard,
            stale_identity,
            &[stale_entry],
            MAX_CACHE_SHARD_BYTES,
        )
        .unwrap();

        let mut current_cache = SourceMessageCache::load();
        assert!(
            current_cache.get(current_identity, source.path()).is_none(),
            "an unchanged v4 Hermes shard must miss under the v5 identity"
        );

        let mut rebuilt = UnifiedMessage::new(
            "hermes",
            "glm-5.2",
            "zai",
            "session",
            1_775_100_000_000,
            TokenBreakdown {
                input: 10,
                ..Default::default()
            },
            0.01,
        );
        rebuilt.mark_provider_reported_cost();
        rebuilt.dedup_key =
            Some("hermes:session:glm-5.2:zai:__hermes_logged_day_v1__:2026-04-01".to_string());
        current_cache.insert(CachedSourceEntry::new(
            current_identity,
            source.path(),
            fingerprint,
            vec![rebuilt.clone()],
            Vec::new(),
            None,
        ));
        current_cache.save_if_dirty();

        let warm = SourceMessageCache::load();
        let entry = warm.get(current_identity, source.path()).unwrap();
        assert_eq!(entry.parser_version, 5);
        assert_eq!(entry.messages, vec![rebuilt]);
    }

    #[test]
    #[serial_test::serial]
    fn zed_observed_growth_is_local_and_conserves_the_snapshot_balance() {
        let home = TempDir::new().unwrap();
        let warm_cache = TempDir::new().unwrap();
        let _cache_env = sandbox_cache_env(warm_cache.path());
        let db = home.path().join("AppData/Local/Zed/threads/threads.db");
        std::fs::create_dir_all(db.parent().unwrap()).unwrap();
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute_batch(
            "CREATE TABLE threads (id TEXT PRIMARY KEY, created_at TEXT, updated_at TEXT, data_type TEXT, data BLOB);",
        )
        .unwrap();
        let write_snapshot = |date: &str, input, output, cache_read, cache_write| {
            let payload = serde_json::json!({
                "title": "A native Zed thread",
                "model": {"provider": "openai-subscribed", "model": "gpt-5.2"},
                "cumulative_token_usage": {
                    "input_tokens": input, "output_tokens": output,
                    "cache_read_input_tokens": cache_read,
                    "cache_creation_input_tokens": cache_write,
                }
            });
            let data = zstd::encode_all(payload.to_string().as_bytes(), 3).unwrap();
            conn.execute(
                "INSERT OR REPLACE INTO threads VALUES ('native', '2026-12-06T12:00:00Z', ?1, 'zstd', ?2)",
                rusqlite::params![format!("{date}T12:00:00Z"), data],
            )
            .unwrap();
        };

        let settings = crate::scanner::ScannerSettings {
            bucket_timezone: Some("UTC".to_owned()),
            ..Default::default()
        };
        let model = HashMap::from([(
            "gpt-5.2".to_owned(),
            crate::pricing::ModelPricing {
                input_cost_per_token: Some(0.001),
                input_cost_per_token_above_128k_tokens: Some(0.004),
                output_cost_per_token: Some(0.002),
                cache_read_input_token_cost: Some(0.0001),
                cache_creation_input_token_cost: Some(0.003),
                ..Default::default()
            },
        )]);
        let pricing = crate::pricing::PricingService::new(model, HashMap::new());
        let local_rows = || {
            crate::parse_all_messages_with_pricing_with_env_strategy(
                home.path().to_str().unwrap(),
                &["zed".to_owned()],
                Some(&pricing),
                false,
                &settings,
            )
        };
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let graph = |requirement| {
            runtime
                .block_on(crate::generate_graph_with_loaded_pricing(
                    crate::ReportOptions {
                        home_dir: Some(home.path().to_str().unwrap().to_owned()),
                        clients: Some(vec!["zed".to_owned()]),
                        scanner_settings: settings.clone(),
                        ..Default::default()
                    },
                    Some(&pricing),
                    requirement,
                    None,
                    crate::sessions::factory_cloud::SubscriptionScope::Verified(None),
                ))
                .unwrap()
        };
        let dates = |rows: &[UnifiedMessage]| {
            rows.iter()
                .map(|row| (row.date.to_string(), row.tokens.total()))
                .collect::<Vec<_>>()
        };

        let original = "2026-12-06".to_owned();
        let continued = "2026-12-07".to_owned();
        write_snapshot(&original, 64, 20, 12, 4);
        let deferred_scan = || {
            crate::parse_all_messages_deferred(
                home.path().to_str().unwrap(),
                &["zed".to_owned()],
                Some(&pricing),
                false,
                &settings,
            )
        };
        let (first, deferred) = deferred_scan();
        let (_, stale) = deferred_scan();
        assert_eq!(dates(&first), [(original.clone(), 100)]);
        write_snapshot(&continued, 96, 30, 18, 6);
        // The source advanced, but the 100-token observation is still the
        // only available baseline until the next scan is persisted.
        deferred.persist();
        assert_eq!(
            dates(&local_rows()),
            [(original.clone(), 100), (continued.clone(), 50)]
        );
        stale.persist();

        for _ in 0..2 {
            let rows = local_rows();
            assert_eq!(
                dates(&rows),
                [(original.clone(), 100), (continued.clone(), 50)]
            );
            assert!(rows.iter().all(|row| {
                row.session_id == "native"
                    && row.session_title.as_deref() == Some("A native Zed thread")
                    && row.billing_identity.id() == Some("openai-subscribed")
            }));
            let aggregate = &crate::sessions::zed::parse_zed_sqlite(&db)[0];
            let total = rows.iter().fold(TokenBreakdown::default(), |mut sum, row| {
                sum += &row.tokens;
                sum
            });
            assert_eq!(total, aggregate.tokens);
            assert_eq!(total.total(), 150);
            assert_eq!(
                rows.iter().map(|row| row.message_count).sum::<i32>(),
                aggregate.message_count
            );

            let local = graph(crate::GraphPricingRequirement::Lenient);
            assert_eq!(
                local
                    .contributions
                    .iter()
                    .map(|day| day.totals.tokens)
                    .collect::<Vec<_>>(),
                [100, 50]
            );
            for requirement in [
                crate::GraphPricingRequirement::LenientSourceOnly,
                crate::GraphPricingRequirement::Submission,
            ] {
                let submitted = graph(requirement);
                assert_eq!(submitted.contributions.len(), 1);
                let day = &submitted.contributions[0];
                assert_eq!(day.date, original);
                assert_eq!(day.token_breakdown, total);
                assert_eq!(day.totals.tokens, 150);
                assert_eq!(day.clients[0].provider_id, "openai-subscribed");
                assert!((submitted.summary.total_cost - local.summary.total_cost).abs() < 1e-9);
            }
        }

        let cold_cache = TempDir::new().unwrap();
        {
            let _cold_env = sandbox_cache_env(cold_cache.path());
            assert_eq!(dates(&local_rows()), [(original.clone(), 150)]);
            assert_eq!(dates(&local_rows()), [(original.clone(), 150)]);
        }

        // A correction can shrink one counter while growing another. A
        // clamped delta would retain stale usage and overstate the balance.
        write_snapshot("2026-12-08", 94, 33, 18, 6);
        assert_eq!(dates(&local_rows()), [(original.clone(), 151)]);
        assert_eq!(dates(&local_rows()), [(original, 151)]);

        // Pricing the slices independently would miss the aggregate's tier.
        write_snapshot("2026-12-09", 100_000, 33, 18, 6);
        let (intermediate, deferred) = deferred_scan();
        assert_eq!(intermediate.len(), 2);
        write_snapshot("2026-12-10", 200_000, 33, 18, 6);
        deferred.persist();
        let rows = local_rows();
        assert_eq!(
            dates(&rows),
            [
                ("2026-12-06".to_owned(), 151),
                ("2026-12-09".to_owned(), 99_906),
                ("2026-12-10".to_owned(), 100_000),
            ],
        );
        let priced_independently: f64 = rows
            .iter()
            .map(|row| pricing.estimate_message(row).cost)
            .sum();
        let submitted = graph(crate::GraphPricingRequirement::Submission)
            .summary
            .total_cost;
        assert!(submitted > priced_independently);
        assert!((rows.iter().map(|row| row.cost).sum::<f64>() - submitted).abs() < 1e-9);
    }

    #[test]
    #[serial_test::serial]
    fn zed_cache_reparses_v1_sqlite_entries_for_subscription_threads() {
        let cache_home = TempDir::new().unwrap();
        let source_home = TempDir::new().unwrap();
        let _cache_env = sandbox_cache_env(cache_home.path());
        let db_path = source_home
            .path()
            .join("AppData/Local/Zed/threads/threads.db");
        std::fs::create_dir_all(db_path.parent().unwrap()).unwrap();
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE threads (id TEXT, updated_at TEXT, data_type TEXT, data BLOB);",
        )
        .unwrap();
        for (id, provider, model) in [
            ("hosted", "zed.dev", "claude-sonnet-4-5"),
            ("native", "openai-subscribed", "gpt-5.2"),
        ] {
            let payload = serde_json::json!({
                "model": {"provider": provider, "model": model},
                "cumulative_token_usage": {"input_tokens": 12, "output_tokens": 3}
            });
            conn.execute(
                "INSERT INTO threads VALUES (?1, '2026-05-01T12:30:00Z', 'json', ?2)",
                rusqlite::params![id, payload.to_string().into_bytes()],
            )
            .unwrap();
        }
        drop(conn);

        let current = CacheIdentity::for_client(ClientId::Zed);
        let old = CacheIdentity {
            parser_version: 1,
            ..current
        };
        let mut stale = test_entry(old, &db_path, "hosted");
        stale.fingerprint = SourceFingerprint::from_sqlite_path(&db_path).unwrap();
        let shard = cache_shard_path(current, &db_path);
        ensure_cache_dir(shard.parent().unwrap()).unwrap();
        write_shard_with_limit(&shard, old, &[stale], MAX_CACHE_SHARD_BYTES).unwrap();

        let graph = tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(crate::generate_graph_with_loaded_pricing(
                crate::ReportOptions {
                    home_dir: Some(source_home.path().to_str().unwrap().to_owned()),
                    clients: Some(vec!["zed".to_owned()]),
                    ..Default::default()
                },
                None,
                crate::GraphPricingRequirement::LenientSourceOnly,
                None,
                crate::sessions::factory_cloud::SubscriptionScope::Verified(None),
            ))
            .unwrap();
        let day = &graph.contributions[0];
        assert_eq!(day.clients.len(), 2);
        let native = day
            .clients
            .iter()
            .find(|row| row.provider_id == "openai-subscribed")
            .unwrap();
        assert_eq!(native.tokens.total(), 15);
        assert_eq!(current.parser_version, 2);
    }

    #[test]
    fn test_unsloth_provider_parser_version_invalidates_v1_entries() {
        assert_eq!(parser_version(ClientId::Unsloth), 2);
    }

    #[test]
    fn test_grok_inference_duration_parser_version_invalidates_v8_entries() {
        // A closed Grok log keeps its fingerprint forever, so only the version
        // bump discards v8 rows (shipped in 4.20.0) that carry no inference
        // duration and still sit on the completion clock. Version 12 also
        // persists the agent-host snapshot clock used when selecting a mirror.
        assert_eq!(parser_version(ClientId::Grok), 12);
    }

    #[test]
    fn test_tencent_buddy_parser_version_invalidates_signed_prompt_entries() {
        assert_eq!(parser_version(ClientId::CodeBuddy), 4);
        assert_eq!(parser_version(ClientId::WorkBuddy), 6);
    }

    #[test]
    #[serial_test::serial]
    fn grok_v7_shard_reparses_unchanged_cost_and_call_count() {
        let cache_home = TempDir::new().unwrap();
        let source_home = TempDir::new().unwrap();
        let _cache_env = sandbox_cache_env(cache_home.path());
        let session_dir = source_home
            .path()
            .join(".grok/sessions/%2Ftmp%2Fprobe/probe-session");
        std::fs::create_dir_all(&session_dir).unwrap();
        let source = session_dir.join("updates.jsonl");
        std::fs::write(
            &source,
            r#"{"method":"session/update","params":{"sessionId":"probe-session","update":{"sessionUpdate":"turn_completed","usage":{"inputTokens":100,"outputTokens":20,"modelCalls":8,"costUsdTicks":12345000000,"modelUsage":{"grok-4.5":{"inputTokens":100,"outputTokens":20,"modelCalls":8,"costUsdTicks":12345000000}}}}},"_meta":{"eventId":"turn-1","agentTimestampMs":1790900001000}}"#,
        )
        .unwrap();

        let current_identity = CacheIdentity::for_client(ClientId::Grok);
        let stale_identity = CacheIdentity {
            namespace: current_identity.namespace,
            parser_version: 7,
        };
        let fingerprint = SourceFingerprint::from_grok_path(&source).unwrap();
        let stale_message = UnifiedMessage::new(
            "grok",
            "grok-4.5",
            "xai",
            "probe-session",
            1_790_900_001_000,
            crate::TokenBreakdown {
                input: 100,
                output: 20,
                ..Default::default()
            },
            0.0,
        );
        let stale_entry = CachedSourceEntry::new(
            stale_identity,
            &source,
            fingerprint.clone(),
            vec![stale_message],
            Vec::new(),
            None,
        );
        let stale_path = cache_shard_path(current_identity, &source);
        ensure_cache_dir(stale_path.parent().unwrap()).unwrap();
        write_shard_with_limit(
            &stale_path,
            stale_identity,
            &[stale_entry],
            MAX_CACHE_SHARD_BYTES,
        )
        .unwrap();

        let messages = crate::parse_all_messages_with_pricing_with_env_strategy(
            source_home.path().to_str().unwrap(),
            &["grok".to_string()],
            None,
            false,
            &crate::scanner::ScannerSettings::default(),
        );
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].message_count, 8);
        assert_eq!(
            messages[0].cost_source,
            crate::sessions::CostSource::ProviderReported
        );
        assert!((messages[0].cost - 1.2345).abs() < 1e-9);
        assert_eq!(
            SourceFingerprint::from_grok_path(&source).unwrap(),
            fingerprint,
            "parser-version invalidation must not require a source rewrite"
        );

        let cache = SourceMessageCache::load();
        let rebuilt = cache
            .get(current_identity, &source)
            .expect("the current parser must replace the stale v7 row");
        assert_eq!(rebuilt.parser_version, current_identity.parser_version);
        assert_eq!(rebuilt.messages[0].message_count, 8);
        assert_eq!(
            rebuilt.messages[0].cost_source,
            crate::sessions::CostSource::ProviderReported
        );
    }

    #[test]
    #[serial_test::serial]
    fn grok_v8_shards_are_reparsed_with_inference_duration() {
        let home = TempDir::new().unwrap();
        let _cache_env = sandbox_cache_env(home.path());
        let path = home.path().join(".grok/logs/unified.jsonl");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, r#"{"ts":"2023-11-14T22:13:20Z","pid":17,"sid":"session-1","msg":"shell.turn.inference_done","ctx":{"prompt_tokens":100,"completion_tokens":25,"model_elapsed_ms":500}}"#).unwrap();
        let fingerprint = SourceFingerprint::from_grok_path(&path).unwrap();
        let current = CacheIdentity::for_client(ClientId::Grok);
        let previous = CacheIdentity {
            namespace: current.namespace,
            parser_version: 8,
        };
        let mut stale = test_entry(previous, &path, "session-1");
        stale.fingerprint = fingerprint.clone();
        stale.messages[0].timestamp = 1_700_000_000_000;
        let shard = cache_shard_path(current, &path);
        ensure_cache_dir(shard.parent().unwrap()).unwrap();
        write_shard_with_limit(&shard, previous, &[stale], MAX_CACHE_SHARD_BYTES).unwrap();

        let cold = crate::parse_all_messages_with_pricing_with_env_strategy(
            home.path().to_str().unwrap(),
            &["grok".to_string()],
            None,
            false,
            &crate::scanner::ScannerSettings::default(),
        );
        assert_eq!(cold.len(), 1);
        assert_eq!(cold[0].timestamp, 1_699_999_999_500);
        assert_eq!(cold[0].duration_ms, Some(500));
        assert_eq!(
            SourceFingerprint::from_grok_path(&path).unwrap(),
            fingerprint
        );
    }

    #[test]
    fn test_opencode_path_identity_parser_version_invalidates_v2_entries() {
        // An id-less JSON file does not change on disk when its fallback key
        // becomes path-scoped, so only this bump retires the colliding v2 key.
        assert_eq!(parser_version(ClientId::OpenCode), 4);
    }

    #[test]
    #[serial_test::serial]
    fn opencode_v2_shards_reparse_idless_json_with_path_identity() {
        let temp_home = TempDir::new().unwrap();
        let _cache_env = sandbox_cache_env(temp_home.path());
        let source_root = TempDir::new().unwrap();
        let source = source_root.path().join("session-a/shared-name.json");
        std::fs::create_dir_all(source.parent().unwrap()).unwrap();
        std::fs::write(
            &source,
            br#"{"sessionID":"session-a","role":"assistant","modelID":"m","providerID":"p","tokens":{"input":10,"output":20,"reasoning":0,"cache":{"read":0,"write":0}},"time":{"created":1700000000000}}"#,
        )
        .unwrap();

        let current_identity = CacheIdentity::for_client(ClientId::OpenCode);
        assert_eq!(current_identity.parser_version, 4);
        let stale_identity = CacheIdentity {
            namespace: current_identity.namespace,
            parser_version: 2,
        };
        let fingerprint = SourceFingerprint::from_path(&source).unwrap();
        let mut stale_message = UnifiedMessage::new(
            current_identity.namespace,
            "m",
            "p",
            "session-a",
            1_700_000_000_000,
            crate::TokenBreakdown {
                input: 10,
                output: 20,
                cache_read: 0,
                cache_write: 0,
                cache_write_1h: 0,
                reasoning: 0,
            },
            0.0,
        );
        stale_message.dedup_key = Some("shared-name".to_string());
        let stale_entry = CachedSourceEntry::new(
            stale_identity,
            &source,
            fingerprint.clone(),
            vec![stale_message],
            Vec::new(),
            None,
        );
        let stale_path = cache_shard_path(current_identity, &source);
        ensure_cache_dir(stale_path.parent().unwrap()).unwrap();
        write_shard_with_limit(
            &stale_path,
            stale_identity,
            &[stale_entry],
            MAX_CACHE_SHARD_BYTES,
        )
        .unwrap();

        let mut cache = SourceMessageCache::load();
        assert!(
            cache.get(current_identity, &source).is_none(),
            "the globally colliding v2 fallback must not survive the parser bump"
        );

        let rebuilt = crate::sessions::opencode::parse_opencode_file(&source)
            .into_iter()
            .collect::<Vec<_>>();
        assert_eq!(rebuilt.len(), 1);
        assert!(rebuilt[0]
            .dedup_key
            .as_deref()
            .is_some_and(|key| key.starts_with("legacy-json-path:")));
        cache.insert(CachedSourceEntry::new(
            current_identity,
            &source,
            fingerprint,
            rebuilt.clone(),
            Vec::new(),
            None,
        ));
        cache.save_if_dirty();

        let warm = SourceMessageCache::load();
        let cached = warm.get(current_identity, &source).unwrap();
        assert_eq!(cached.parser_version, 4);
        assert_eq!(cached.messages, rebuilt);
    }

    #[test]
    fn test_droid_usage_anchor_parser_version_invalidates_v1_entries() {
        // A finished Droid session's settings.json is never rewritten again, so
        // its fingerprint keeps matching and only the version bump discards the
        // v1 lock-timestamp anchor.
        assert_eq!(parser_version(ClientId::Droid), 11);
    }

    #[test]
    #[serial_test::serial]
    fn droid_v10_cache_keeps_small_baselines_and_discards_oversized_mtime_rows() {
        let temp = TempDir::new().unwrap();
        let _cache_env = sandbox_cache_env(temp.path());
        let previous = CacheIdentity::for_client_at_version(ClientId::Droid, 10);
        let current = CacheIdentity::for_client(ClientId::Droid);
        for (stem, transcript_size) in [
            ("small", 11),
            ("large", crate::sessions::droid::MAX_TRANSCRIPT_BYTES + 1),
        ] {
            let settings = temp.path().join(format!("{stem}.settings.json"));
            let transcript = temp.path().join(format!("{stem}.jsonl"));
            std::fs::write(&settings, "{}").unwrap();
            File::create(&transcript)
                .unwrap()
                .set_len(transcript_size)
                .unwrap();
            let fingerprint =
                match SourceFingerprint::check_droid_path_samples_only(&settings, None).unwrap() {
                    FingerprintStatus::Changed(fingerprint) => fingerprint,
                    FingerprintStatus::Unchanged => unreachable!(),
                };
            let legacy = CachedSourceEntry::new(
                previous,
                &settings,
                fingerprint,
                vec![keyed_message("droid", stem, "legacy")],
                Vec::new(),
                None,
            );
            let path = cache_shard_path(previous, &settings);
            ensure_cache_dir(path.parent().unwrap()).unwrap();
            write_shard_with_limit(&path, previous, &[legacy], MAX_CACHE_SHARD_BYTES).unwrap();

            let ShardReadStatus::Migrated(entries) = read_shard(&path, current) else {
                panic!("expected a selective Droid v10 migration");
            };
            assert_eq!(entries.len(), usize::from(stem == "small"));
        }
    }

    #[test]
    #[serial_test::serial]
    fn droid_cache_does_not_let_a_stale_scan_replace_a_newer_checkpoint() {
        let cache_dir = TempDir::new().unwrap();
        let _cache_env = sandbox_cache_env(cache_dir.path());
        let source_dir = TempDir::new().unwrap();
        let settings = source_dir.path().join("session.settings.json");
        let transcript = source_dir.path().join("session.jsonl");
        let identity = CacheIdentity::for_client(ClientId::Droid);

        let snapshot = |contents: &str, checkpoint| {
            std::fs::write(&settings, contents).unwrap();
            let fingerprint = SourceFingerprint::from_droid_path(&settings).unwrap();
            CachedSourceEntry::new(
                identity,
                &settings,
                fingerprint,
                vec![keyed_message("droid", "session", contents)],
                Vec::new(),
                None,
            )
            .with_droid_checkpoint(crate::sessions::droid::DroidCheckpoint {
                accrued_offset: checkpoint,
                pending_messages: 0,
            })
        };

        std::fs::write(&transcript, "previous").unwrap();
        let mut stale = SourceMessageCache::load();
        stale.insert(snapshot("old", 8));
        std::fs::write(&transcript, "previous; latest").unwrap();
        let mut current = SourceMessageCache::load();
        current.insert(snapshot("new snapshot", 16));
        current.save_if_dirty();
        stale.save_if_dirty();

        let restored = SourceMessageCache::load().get(identity, &settings).unwrap();
        assert_eq!(restored.droid_checkpoint.unwrap().accrued_offset, 16);
        assert_eq!(
            restored.messages[0].dedup_key.as_deref(),
            Some("new snapshot")
        );
    }

    #[test]
    #[serial_test::serial]
    fn openclaw_compressed_archives_discard_cached_empty_v1_results() {
        let temp_home = TempDir::new().unwrap();
        let _cache_env = sandbox_cache_env(temp_home.path());
        let source = temp_home.path().join("session.jsonl.deleted.timestamp.zst");
        let content = br#"{"type":"message","message":{"role":"assistant","model":"example","usage":{"input":100},"timestamp":1700000000000}}"#;
        fs::write(&source, zstd::encode_all(&content[..], 0).unwrap()).unwrap();
        let identity = CacheIdentity::for_client(ClientId::OpenClaw);
        let old_identity = CacheIdentity {
            parser_version: 1,
            ..identity
        };
        let fingerprint = SourceFingerprint::from_path(&source).unwrap();
        let entry = CachedSourceEntry::new(
            old_identity,
            &source,
            fingerprint.clone(),
            Vec::new(),
            Vec::new(),
            None,
        );
        let shard = cache_shard_path(identity, &source);
        ensure_cache_dir(shard.parent().unwrap()).unwrap();
        write_shard_with_limit(&shard, old_identity, &[entry], MAX_CACHE_SHARD_BYTES).unwrap();

        let mut cache = SourceMessageCache::load();
        assert!(cache.get(identity, &source).is_none());
        let parsed = crate::sessions::openclaw::parse_openclaw_transcript(&source);
        assert_eq!(parsed.len(), 1);
        cache.insert(CachedSourceEntry::new(
            identity,
            &source,
            fingerprint,
            parsed.clone(),
            Vec::new(),
            None,
        ));
        cache.save_if_dirty();
        let warm = SourceMessageCache::load();
        assert_eq!(warm.get(identity, &source).unwrap().messages, parsed);
    }

    #[test]
    #[serial_test::serial]
    fn codex_compressed_archives_discard_cached_empty_v11_results() {
        let temp_home = TempDir::new().unwrap();
        let _cache_env = sandbox_cache_env(temp_home.path());
        let source = temp_home.path().join("rollout.jsonl.zst");
        let content = br#"{"timestamp":"2026-10-01T00:00:00Z","type":"turn_context","payload":{"model":"gpt-5"}}
{"timestamp":"2026-10-01T00:00:01Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":140,"cached_input_tokens":30,"output_tokens":20,"reasoning_output_tokens":10,"total_tokens":160},"last_token_usage":{"input_tokens":140,"cached_input_tokens":30,"output_tokens":20,"reasoning_output_tokens":10,"total_tokens":160}}}}"#;
        fs::write(&source, zstd::encode_all(&content[..], 0).unwrap()).unwrap();
        let identity = CacheIdentity::for_client(ClientId::Codex);
        let old_identity = CacheIdentity {
            parser_version: 11,
            ..identity
        };
        let fingerprint = SourceFingerprint::from_path(&source).unwrap();
        let entry = CachedSourceEntry::new(
            old_identity,
            &source,
            fingerprint.clone(),
            Vec::new(),
            Vec::new(),
            None,
        );
        let shard = cache_shard_path(identity, &source);
        ensure_cache_dir(shard.parent().unwrap()).unwrap();
        write_shard_with_limit(&shard, old_identity, &[entry], MAX_CACHE_SHARD_BYTES).unwrap();

        let mut cache = SourceMessageCache::load();
        assert!(cache.get(identity, &source).is_none());
        let parsed = crate::sessions::codex::parse_codex_file(&source);
        assert_eq!(parsed.len(), 1);
        cache.insert(CachedSourceEntry::new(
            identity,
            &source,
            fingerprint,
            parsed.clone(),
            Vec::new(),
            None,
        ));
        cache.save_if_dirty();
        let warm = SourceMessageCache::load();
        assert_eq!(warm.get(identity, &source).unwrap().messages, parsed);
    }

    #[test]
    #[serial_test::serial]
    fn codex_v15_shards_are_reparsed_with_compaction_usage_records() {
        // A context compaction request's usage is only in its
        // `token_usage_record`; the token_count after `compacted` does not
        // advance. A finished rollout keeps its fingerprint, and the loader
        // serves a nonempty entry for an unchanged file without calling the
        // parser, so only the version bump can retire a v15 entry (written
        // with v15's fallback-dedup state) that holds the rollout without the
        // compaction.
        let temp_home = TempDir::new().unwrap();
        let _cache_env = sandbox_cache_env(temp_home.path());
        let source = temp_home
            .path()
            .join("rollout-2026-10-01T00-00-00-01a0f000-0000-7000-8000-000000000001.jsonl");
        fs::write(
            &source,
            br#"{"timestamp":"2026-10-01T00:00:00Z","type":"session_meta","payload":{"id":"01a0f000-0000-7000-8000-000000000001","originator":"codex_vscode","source":"vscode","model_provider":"openai"}}
{"timestamp":"2026-10-01T00:01:00Z","type":"turn_context","payload":{"turn_id":"turn-1","model":"gpt-5.5"}}
{"timestamp":"2026-10-01T00:01:05Z","type":"token_usage_record","payload":{"turn_id":"turn-1","response_id":"resp-1","usage":{"input_tokens":100,"cached_input_tokens":80,"output_tokens":10,"total_tokens":110}}}
{"timestamp":"2026-10-01T00:01:05.005Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":100,"cached_input_tokens":80,"output_tokens":10,"total_tokens":110},"last_token_usage":{"input_tokens":100,"cached_input_tokens":80,"output_tokens":10,"total_tokens":110}}}}
{"timestamp":"2026-10-01T00:02:00Z","type":"event_msg","payload":{"type":"task_started","turn_id":"turn-2"}}
{"timestamp":"2026-10-01T00:02:00.005Z","type":"token_usage_record","payload":{"turn_id":"turn-2","response_id":"resp-2","usage":{"input_tokens":500,"cached_input_tokens":200,"output_tokens":40,"total_tokens":540}}}
{"timestamp":"2026-10-01T00:02:00.010Z","type":"compacted","payload":{"message":"","replacement_history":[]}}
{"timestamp":"2026-10-01T00:02:00.020Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":100,"cached_input_tokens":80,"output_tokens":10,"total_tokens":110},"last_token_usage":{"input_tokens":0,"output_tokens":0,"total_tokens":0}}}}
"#,
        )
        .unwrap();

        let identity = CacheIdentity::for_client(ClientId::Codex);
        let stale_identity = CacheIdentity {
            parser_version: 15,
            ..identity
        };
        let fingerprint = SourceFingerprint::from_path(&source).unwrap();
        // What v15 cached: the token_count row of turn 1 only.
        let stale_entry = CachedSourceEntry::new(
            stale_identity,
            &source,
            fingerprint.clone(),
            vec![UnifiedMessage::new(
                identity.namespace,
                "gpt-5.5",
                "openai",
                "01a0f000-0000-7000-8000-000000000001",
                1790812865000,
                TokenBreakdown {
                    input: 20,
                    output: 10,
                    cache_read: 80,
                    cache_write: 0,
                    cache_write_1h: 0,
                    reasoning: 0,
                },
                0.0,
            )],
            Vec::new(),
            None,
        );
        let shard = cache_shard_path(identity, &source);
        ensure_cache_dir(shard.parent().unwrap()).unwrap();
        write_shard_with_limit(
            &shard,
            stale_identity,
            &[stale_entry],
            MAX_CACHE_SHARD_BYTES,
        )
        .unwrap();

        let mut cache = SourceMessageCache::load();
        assert!(
            cache.get(identity, &source).is_none(),
            "a v15 entry lacks the compaction's usage and must not be served"
        );
        assert_eq!(SourceFingerprint::from_path(&source).unwrap(), fingerprint);
        let parsed = crate::sessions::codex::parse_codex_file(&source);
        assert_eq!(parsed.len(), 2);
        assert_eq!(
            parsed.iter().map(|m| m.tokens.total()).sum::<i64>(),
            110 + 540
        );
        cache.insert(CachedSourceEntry::new(
            identity,
            &source,
            fingerprint,
            parsed.clone(),
            Vec::new(),
            None,
        ));
        cache.save_if_dirty();
        let warm = SourceMessageCache::load();
        let cached = warm.get(identity, &source).unwrap();
        assert_eq!(cached.parser_version, 22);
        assert_eq!(cached.messages, parsed);
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn codex_v17_shards_are_reparsed_with_terminal_usage_records() {
        // A response cut off before token_count leaves its usage only in a
        // `token_usage_record`; turn_aborted proves that no confirmation can
        // follow. A finished rollout keeps its fingerprint, and the loader
        // serves a nonempty entry for an unchanged file without calling the
        // parser, so only the version bump can retire the undercounted v17
        // entry and include the terminal turn's usage.
        let temp_home = TempDir::new().unwrap();
        let _cache_env = sandbox_cache_env(temp_home.path());
        let sessions = temp_home.path().join(".codex/sessions/2026/10/01");
        fs::create_dir_all(&sessions).unwrap();
        let source =
            sessions.join("rollout-2026-10-01T00-00-00-01a0f000-0000-7000-8000-000000000001.jsonl");
        fs::write(
            &source,
            br#"{"timestamp":"2026-10-01T00:00:00Z","type":"session_meta","payload":{"id":"01a0f000-0000-7000-8000-000000000001","originator":"codex_vscode","source":"vscode","model_provider":"openai"}}
{"timestamp":"2026-10-01T00:01:00Z","type":"turn_context","payload":{"turn_id":"turn-1","model":"gpt-5.5"}}
{"timestamp":"2026-10-01T00:01:05Z","type":"token_usage_record","payload":{"turn_id":"turn-1","response_id":"resp-1","usage":{"input_tokens":100,"cached_input_tokens":80,"output_tokens":10,"total_tokens":110}}}
{"timestamp":"2026-10-01T00:01:05.005Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":100,"cached_input_tokens":80,"output_tokens":10,"total_tokens":110},"last_token_usage":{"input_tokens":100,"cached_input_tokens":80,"output_tokens":10,"total_tokens":110}}}}
{"timestamp":"2026-10-01T00:02:00Z","type":"event_msg","payload":{"type":"task_started","turn_id":"turn-2"}}
{"timestamp":"2026-10-01T00:02:00.005Z","type":"token_usage_record","payload":{"turn_id":"turn-2","response_id":"resp-2","usage":{"input_tokens":500,"cached_input_tokens":200,"output_tokens":40,"total_tokens":540}}}
{"timestamp":"2026-10-01T00:02:00.010Z","type":"event_msg","payload":{"type":"turn_aborted","turn_id":"turn-2"}}
"#,
        )
        .unwrap();

        let identity = CacheIdentity::for_client(ClientId::Codex);
        let stale_identity = CacheIdentity {
            parser_version: 17,
            ..identity
        };
        let fingerprint = SourceFingerprint::from_path(&source).unwrap();
        // What v17 cached: the token_count row of turn 1 only. Its incremental
        // metadata is valid for the unchanged file, so generation v17 would
        // reuse this undercounted row instead of reparsing.
        let stale_entry = CachedSourceEntry::new(
            stale_identity,
            &source,
            fingerprint.clone(),
            vec![UnifiedMessage::new(
                identity.namespace,
                "gpt-5.5",
                "openai",
                "01a0f000-0000-7000-8000-000000000001",
                1790812865000,
                TokenBreakdown {
                    input: 20,
                    output: 10,
                    cache_read: 80,
                    cache_write: 0,
                    cache_write_1h: 0,
                    reasoning: 0,
                },
                0.0,
            )],
            Vec::new(),
            Some(CodexIncrementalCache {
                state: CodexParseState::default(),
                consumed_offset: fingerprint.size,
                ends_with_newline: true,
                prefix_hash: fingerprint.content_hash,
            }),
        );
        assert!(codex_cache_entry_matches_fingerprint(
            &stale_entry,
            &fingerprint
        ));
        let shard = cache_shard_path(identity, &source);
        ensure_cache_dir(shard.parent().unwrap()).unwrap();
        write_shard_with_limit(
            &shard,
            stale_identity,
            &[stale_entry],
            MAX_CACHE_SHARD_BYTES,
        )
        .unwrap();

        assert_eq!(SourceFingerprint::from_path(&source).unwrap(), fingerprint);
        let options = crate::LocalParseOptions {
            home_dir: Some(temp_home.path().to_string_lossy().into_owned()),
            use_env_roots: false,
            clients: Some(vec!["codex".to_string()]),
            ..crate::LocalParseOptions::default()
        };

        // Drive the complete production scanner/cache path. It must reject
        // the unchanged v17 entry and fully parse the terminal turn.
        let reparsed = crate::parse_local_unified_messages_with_pricing(options.clone(), None)
            .await
            .unwrap();
        assert_eq!(reparsed.len(), 2);
        assert_eq!(
            reparsed
                .iter()
                .map(|message| message.tokens.total())
                .sum::<i64>(),
            110 + 540
        );

        let fresh_cache = SourceMessageCache::load();
        let fresh_entry = fresh_cache
            .get(identity, &source)
            .expect("the production scan must persist the rebuilt shard");
        assert_eq!(fresh_entry.parser_version, 22);
        assert!(
            codex_cache_entry_matches_fingerprint(&fresh_entry, &fingerprint),
            "the rebuilt shard must carry valid incremental metadata"
        );

        // Scan again through the same production path and verify that the
        // valid warm entry preserves the reparsed result.
        let cached = crate::parse_local_unified_messages_with_pricing(options, None)
            .await
            .unwrap();
        assert_eq!(cached, reparsed);
        let warm_cache = SourceMessageCache::load();
        let warm_entry = warm_cache.get(identity, &source).unwrap();
        assert!(codex_cache_entry_matches_fingerprint(
            &warm_entry,
            &fingerprint
        ));
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn codex_v18_shards_are_reparsed_for_opencodex_attribution() {
        // The OpenCodex combo overlay rewrites the reported model/provider of
        // already-cached Codex rows. A v18 entry with a valid fingerprint
        // would otherwise keep the virtual selector forever, so only the
        // version bump can retire it. The stale entry deliberately holds
        // wrong tokens, so a warm replay of the old row cannot pass.
        let temp_home = TempDir::new().unwrap();
        let _cache_env = sandbox_cache_env(temp_home.path());
        let sessions = temp_home.path().join(".codex/sessions/2026/10/01");
        fs::create_dir_all(&sessions).unwrap();
        let source =
            sessions.join("rollout-2026-10-01T00-00-00-01a0f000-0000-7000-8000-000000000001.jsonl");
        fs::write(
            &source,
            br#"{"timestamp":"2026-10-01T00:00:00Z","type":"session_meta","payload":{"id":"01a0f000-0000-7000-8000-000000000001","originator":"codex_vscode","source":"vscode","model_provider":"openai"}}
{"timestamp":"2026-10-01T00:01:00Z","type":"turn_context","payload":{"turn_id":"turn-1","model":"gpt-5.5"}}
{"timestamp":"2026-10-01T00:01:05Z","type":"token_usage_record","payload":{"turn_id":"turn-1","response_id":"resp-1","usage":{"input_tokens":100,"cached_input_tokens":80,"output_tokens":10,"total_tokens":110}}}
{"timestamp":"2026-10-01T00:01:05.005Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":100,"cached_input_tokens":80,"output_tokens":10,"total_tokens":110},"last_token_usage":{"input_tokens":100,"cached_input_tokens":80,"output_tokens":10,"total_tokens":110}}}}
{"timestamp":"2026-10-01T00:02:00Z","type":"event_msg","payload":{"type":"task_started","turn_id":"turn-2"}}
{"timestamp":"2026-10-01T00:02:00.005Z","type":"token_usage_record","payload":{"turn_id":"turn-2","response_id":"resp-2","usage":{"input_tokens":500,"cached_input_tokens":200,"output_tokens":40,"total_tokens":540}}}
{"timestamp":"2026-10-01T00:02:00.010Z","type":"event_msg","payload":{"type":"turn_aborted","turn_id":"turn-2"}}
"#,
        )
        .unwrap();

        let identity = CacheIdentity::for_client(ClientId::Codex);
        let stale_identity = CacheIdentity {
            parser_version: 18,
            ..identity
        };
        let fingerprint = SourceFingerprint::from_path(&source).unwrap();
        // What v18 cached: an intentionally wrong single-token row. Its incremental
        // metadata is valid for the unchanged file, so generation v18 would
        // reuse this undercounted row instead of reparsing.
        let stale_entry = CachedSourceEntry::new(
            stale_identity,
            &source,
            fingerprint.clone(),
            vec![UnifiedMessage::new(
                identity.namespace,
                "gpt-5.5",
                "openai",
                "01a0f000-0000-7000-8000-000000000001",
                1790812865000,
                TokenBreakdown {
                    input: 1,
                    ..Default::default()
                },
                0.0,
            )],
            Vec::new(),
            Some(CodexIncrementalCache {
                state: CodexParseState::default(),
                consumed_offset: fingerprint.size,
                ends_with_newline: true,
                prefix_hash: fingerprint.content_hash,
            }),
        );
        assert!(codex_cache_entry_matches_fingerprint(
            &stale_entry,
            &fingerprint
        ));
        let shard = cache_shard_path(identity, &source);
        ensure_cache_dir(shard.parent().unwrap()).unwrap();
        write_shard_with_limit(
            &shard,
            stale_identity,
            &[stale_entry],
            MAX_CACHE_SHARD_BYTES,
        )
        .unwrap();

        assert_eq!(SourceFingerprint::from_path(&source).unwrap(), fingerprint);
        let options = crate::LocalParseOptions {
            home_dir: Some(temp_home.path().to_string_lossy().into_owned()),
            use_env_roots: false,
            clients: Some(vec!["codex".to_string()]),
            ..crate::LocalParseOptions::default()
        };

        // Drive the complete production scanner/cache path. It must reject
        // the unchanged v17 entry and fully parse the terminal turn.
        let reparsed = crate::parse_local_unified_messages_with_pricing(options.clone(), None)
            .await
            .unwrap();
        assert_eq!(reparsed.len(), 2);
        assert_eq!(
            reparsed
                .iter()
                .map(|message| message.tokens.total())
                .sum::<i64>(),
            110 + 540
        );

        let fresh_cache = SourceMessageCache::load();
        let fresh_entry = fresh_cache
            .get(identity, &source)
            .expect("the production scan must persist the rebuilt shard");
        assert_eq!(fresh_entry.parser_version, 22);
        assert!(
            codex_cache_entry_matches_fingerprint(&fresh_entry, &fingerprint),
            "the rebuilt shard must carry valid incremental metadata"
        );

        // Scan again through the same production path and verify that the
        // valid warm entry preserves the reparsed result.
        let cached = crate::parse_local_unified_messages_with_pricing(options, None)
            .await
            .unwrap();
        assert_eq!(cached, reparsed);
        let warm_cache = SourceMessageCache::load();
        let warm_entry = warm_cache.get(identity, &source).unwrap();
        assert!(codex_cache_entry_matches_fingerprint(
            &warm_entry,
            &fingerprint
        ));
    }

    #[test]
    #[serial_test::serial]
    fn codex_v19_shards_are_reparsed_for_review_parent_diagnostic() {
        // A finished `codex review` parent is never written again, so its v19
        // entry keeps a valid fingerprint. Only the version bump lets the parser
        // see the `EnteredReviewMode` item and stop reporting it.
        let temp_home = TempDir::new().unwrap();
        let _cache_env = sandbox_cache_env(temp_home.path());
        let mut tui = crate::tui_signal::TuiActiveGuard::capture();
        tui.set(true);
        let sessions = temp_home.path().join(".codex/sessions/2026/09/01");
        fs::create_dir_all(&sessions).unwrap();
        let source =
            sessions.join("rollout-2026-09-01T10-00-00-00000000-0000-7000-8000-000000000001.jsonl");
        // The review parent rollout from #1516.
        fs::write(&source, crate::sessions::codex::CODEX_REVIEW_PARENT_FIXTURE).unwrap();

        let identity = CacheIdentity::for_client(ClientId::Codex);
        let stale_identity = CacheIdentity {
            parser_version: 19,
            ..identity
        };
        let fingerprint = SourceFingerprint::from_path(&source).unwrap();
        // What 4.20.0 cached for the parent: active, no ledger, no review flags.
        let stale_entry = CachedSourceEntry::new(
            stale_identity,
            &source,
            fingerprint.clone(),
            Vec::new(),
            Vec::new(),
            Some(CodexIncrementalCache {
                state: CodexParseState {
                    has_own_activity: true,
                    ..CodexParseState::default()
                },
                consumed_offset: fingerprint.size,
                ends_with_newline: true,
                prefix_hash: fingerprint.content_hash,
            }),
        );
        let shard = cache_shard_path(identity, &source);
        ensure_cache_dir(shard.parent().unwrap()).unwrap();
        write_shard_with_limit(
            &shard,
            stale_identity,
            &[stale_entry],
            MAX_CACHE_SHARD_BYTES,
        )
        .unwrap();

        let scan = || {
            crate::parse_all_messages_with_pricing_with_env_strategy(
                temp_home.path().to_str().unwrap(),
                &["codex".to_string()],
                None,
                false,
                &crate::scanner::ScannerSettings::default(),
            )
        };
        let missing_usage_warnings = || {
            crate::tui_signal::take_deferred_stderr_for_test()
                .into_iter()
                .filter(|m| m.contains("contain Codex activity but no supported usage records"))
                .count()
        };

        // Cold (stale v19 entry rejected) and warm (fresh v21 entry).
        for _ in 0..2 {
            assert!(scan().is_empty());
            assert_eq!(missing_usage_warnings(), 0);
        }
        let entry = SourceMessageCache::load().get(identity, &source).unwrap();
        assert_eq!(entry.parser_version, 22);
        let state = &entry.codex_incremental.as_ref().unwrap().state;
        assert!(state.has_entered_review_mode);
        assert!(!state.has_own_turn_context);
    }

    #[test]
    #[serial_test::serial]
    fn openclaw_v4_shards_are_reparsed_with_import_archive_session_ids() {
        // `openclaw doctor` parks unreferenced legacy JSONL under
        // `session-sqlite-import-archive/archive-tier.<session id>.jsonl
        // .imported-<ts>` and never writes to it again, so its fingerprint
        // stays valid for good. A v4 entry holds the file's rows under the
        // archived spelling of the session id, and the loader serves a
        // nonempty entry for an unchanged file without calling the parser,
        // so only the version bump can retire it.
        let temp_home = TempDir::new().unwrap();
        let _cache_env = sandbox_cache_env(temp_home.path());
        let archive = temp_home
            .path()
            .join("agents/main")
            .join(crate::sessions::openclaw::OPENCLAW_IMPORT_ARCHIVE_DIRNAME);
        fs::create_dir_all(&archive).unwrap();
        let source = archive
            .join("archive-tier.3139ce31-e15e-4f1b-a4b0-350a525f4331.jsonl.imported-1788148544385");
        fs::write(
            &source,
            br#"{"type":"message","id":"msg1","message":{"role":"assistant","content":[],"provider":"openai","model":"gpt-5.4","usage":{"input":10,"output":5},"timestamp":1700000000000}}"#,
        )
        .unwrap();

        let identity = CacheIdentity::for_client(ClientId::OpenClaw);
        let stale_identity = CacheIdentity {
            parser_version: 4,
            ..identity
        };
        let fingerprint = SourceFingerprint::from_path(&source).unwrap();
        let stale_entry = CachedSourceEntry::new(
            stale_identity,
            &source,
            fingerprint.clone(),
            vec![UnifiedMessage::new(
                identity.namespace,
                "gpt-5.4",
                "openai",
                "archive-tier.3139ce31-e15e-4f1b-a4b0-350a525f4331",
                1700000000000,
                TokenBreakdown {
                    input: 10,
                    output: 5,
                    cache_read: 0,
                    cache_write: 0,
                    cache_write_1h: 0,
                    reasoning: 0,
                },
                0.0,
            )],
            Vec::new(),
            None,
        );
        let shard = cache_shard_path(identity, &source);
        ensure_cache_dir(shard.parent().unwrap()).unwrap();
        write_shard_with_limit(
            &shard,
            stale_identity,
            &[stale_entry],
            MAX_CACHE_SHARD_BYTES,
        )
        .unwrap();

        let mut cache = SourceMessageCache::load();
        assert!(
            cache.get(identity, &source).is_none(),
            "a v4 entry names the session by its archived spelling and must not be served"
        );
        assert_eq!(SourceFingerprint::from_path(&source).unwrap(), fingerprint);
        let parsed = crate::sessions::openclaw::parse_openclaw_transcript(&source);
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].session_id, "3139ce31-e15e-4f1b-a4b0-350a525f4331");
        cache.insert(CachedSourceEntry::new(
            identity,
            &source,
            fingerprint,
            parsed.clone(),
            Vec::new(),
            None,
        ));
        cache.save_if_dirty();
        let warm = SourceMessageCache::load();
        let cached = warm.get(identity, &source).unwrap();
        assert_eq!(cached.parser_version, parser_version(ClientId::OpenClaw));
        assert_eq!(cached.messages, parsed);
    }

    #[test]
    #[serial_test::serial]
    fn openclaw_v8_sqlite_shards_are_reparsed_with_archived_rows() {
        use crate::sessions::openclaw::{scan_openclaw_sqlite, test_fixtures::*};
        let temp_home = TempDir::new().unwrap();
        let _cache_env = sandbox_cache_env(temp_home.path());
        let source = temp_home.path().join("openclaw-agent.sqlite");
        let conn = create_compressed_agent_db(&source);
        let plain = assistant_event(
            "a1",
            "openai",
            "gpt-4.1",
            r#"{"input":100,"output":20}"#,
            1_756_548_001_000,
        );
        let compressed = assistant_event(
            "a2",
            "openai",
            "gpt-4.1",
            r#"{"input":300,"output":40}"#,
            1_756_548_002_000,
        );
        insert_event(&conn, "sess-a", 0, &plain, 1_756_548_001_000);
        insert_compressed_event(&conn, "sess-a", 1, &compressed, 1_756_548_002_000);
        let archived = assistant_event(
            "a3",
            "openai",
            "gpt-4.1",
            r#"{"input":500,"output":60}"#,
            1_756_548_003_000,
        );
        insert_archive(&conn, "sess-a", "deleted", &archived, true);
        drop(conn);
        let parsed = scan_openclaw_sqlite(&source);
        assert!(parsed.complete);
        assert_eq!(parsed.messages.len(), 3);

        let identity = CacheIdentity::for_client(ClientId::OpenClaw);
        let stale_identity = CacheIdentity {
            parser_version: 8,
            ..identity
        };
        let fingerprint = SourceFingerprint::from_sqlite_path(&source).unwrap();
        let stale_entry = CachedSourceEntry::new(
            stale_identity,
            &source,
            fingerprint.clone(),
            parsed.messages[..2].to_vec(),
            Vec::new(),
            None,
        );
        let shard = cache_shard_path(identity, &source);
        ensure_cache_dir(shard.parent().unwrap()).unwrap();
        write_shard_with_limit(
            &shard,
            stale_identity,
            &[stale_entry],
            MAX_CACHE_SHARD_BYTES,
        )
        .unwrap();

        let mut cache = SourceMessageCache::load();
        assert!(
            cache.get(identity, &source).is_none(),
            "v8's nonempty archive undercount must be discarded"
        );
        assert_eq!(
            SourceFingerprint::from_sqlite_path(&source).unwrap(),
            fingerprint
        );
        let reparsed = scan_openclaw_sqlite(&source);
        assert!(reparsed.complete);
        assert_eq!(reparsed.messages, parsed.messages);
        cache.insert(CachedSourceEntry::new(
            identity,
            &source,
            fingerprint,
            reparsed.messages.clone(),
            Vec::new(),
            None,
        ));
        cache.save_if_dirty();
        let warm = SourceMessageCache::load();
        assert_eq!(
            warm.get(identity, &source).unwrap().messages,
            reparsed.messages
        );
    }

    #[test]
    #[serial_test::serial]
    fn openclaw_v5_empty_shards_are_rejected_before_cli_auth_reclassification() {
        // Legacy CLI-auth Codex rollout bytes never change after their former
        // OpenClaw-transcript parse cached them as empty, so v6 must retire the
        // unchanged v5 shard before the location-based parser can read them.
        let temp_home = TempDir::new().unwrap();
        let _cache_env = sandbox_cache_env(temp_home.path());
        let source = temp_home.path().join(
            "agents/main/agent/cli-auth/codex/default/sessions/2026/08/30/rollout-2026-08-30T10-00-00-0192f3a4-5b6c-7d8e-9f01-23456789abcd.jsonl",
        );
        fs::create_dir_all(source.parent().unwrap()).unwrap();
        fs::write(
            &source,
            br#"{"timestamp":"2026-08-30T10:00:00Z","type":"session_meta","payload":{"id":"0192f3a4-5b6c-7d8e-9f01-23456789abcd","originator":"codex_exec","source":"exec"}}"#,
        )
        .unwrap();

        let identity = CacheIdentity::for_client(ClientId::OpenClaw);
        let stale_identity = CacheIdentity {
            parser_version: 5,
            ..identity
        };
        let fingerprint = SourceFingerprint::from_path(&source).unwrap();
        let stale_entry = CachedSourceEntry::new(
            stale_identity,
            &source,
            fingerprint.clone(),
            Vec::new(),
            Vec::new(),
            None,
        );
        let shard = cache_shard_path(identity, &source);
        ensure_cache_dir(shard.parent().unwrap()).unwrap();
        write_shard_with_limit(
            &shard,
            stale_identity,
            &[stale_entry],
            MAX_CACHE_SHARD_BYTES,
        )
        .unwrap();

        let cache = SourceMessageCache::load();
        assert!(
            cache.get(identity, &source).is_none(),
            "a v5 empty transcript entry must not mask a legacy CLI-auth rollout"
        );
        assert_eq!(SourceFingerprint::from_path(&source).unwrap(), fingerprint);
    }

    #[test]
    fn test_dsh_attempt_identity_parser_version_invalidates_v6_entries() {
        // DSH transcript files are append-only, so v6 cache entries keep the
        // old cross-session attempt keys unless the source is reparsed. The
        // v7->v8 bump retires rows parsed without generation durations.
        assert_eq!(parser_version(ClientId::Dsh), 10);
    }

    /// Names the row that only a served cache can put in a report. No DSH
    /// transcript in this repo produces it, so its presence is proof the scan
    /// read the cache and its absence is proof the scan parsed the source.
    const DSH_CACHE_MARKER: &str = "cache-only-marker";

    fn cache_only_marker_row() -> UnifiedMessage {
        UnifiedMessage::new(
            "dsh",
            format!("{DSH_CACHE_MARKER}-model"),
            format!("{DSH_CACHE_MARKER}-provider"),
            format!("{DSH_CACHE_MARKER}-session"),
            1,
            crate::TokenBreakdown {
                input: 12345,
                output: 678,
                cache_read: 90,
                cache_write: 9,
                cache_write_1h: 0,
                reasoning: 0,
            },
            0.0,
        )
    }

    fn report_carries_the_cache_marker(messages: &[UnifiedMessage]) -> bool {
        messages.iter().any(|message| {
            message.model_id.contains(DSH_CACHE_MARKER)
                || message.provider_id.contains(DSH_CACHE_MARKER)
                || message.session_id.contains(DSH_CACHE_MARKER)
        })
    }

    /// A marker row tagged with a label, so a report can be asked not merely
    /// *whether* a cache-only row reached it but *which* seeded shard produced
    /// it. A whole-cache load bug that serves a stale shard surfaces that
    /// shard's label specifically -- something an unlabelled marker, shared by
    /// every seeded shard, cannot tell apart from the current shard being
    /// served as intended.
    fn named_marker_row(label: &str) -> UnifiedMessage {
        UnifiedMessage::new(
            "dsh",
            format!("{DSH_CACHE_MARKER}-{label}-model"),
            format!("{DSH_CACHE_MARKER}-{label}-provider"),
            format!("{DSH_CACHE_MARKER}-{label}-session"),
            1,
            crate::TokenBreakdown {
                input: 12345,
                output: 678,
                cache_read: 90,
                cache_write: 9,
                cache_write_1h: 0,
                reasoning: 0,
            },
            0.0,
        )
    }

    fn report_carries_marker_labelled(messages: &[UnifiedMessage], label: &str) -> bool {
        let needle = format!("{DSH_CACHE_MARKER}-{label}-");
        messages.iter().any(|message| {
            message.model_id.contains(&needle)
                || message.provider_id.contains(&needle)
                || message.session_id.contains(&needle)
        })
    }

    /// Seeds one marker row per transcript into shards whose envelope carries
    /// `seeded_version`, and asserts each shard then reads the way the version
    /// implies: stale when it is a predecessor's, current when it is the
    /// running one. [`seed_dsh_cache_at_version`] and the mixed-shard test both
    /// build their caches through this; the two directions are what a *mixed*
    /// cache pairs in a single load.
    ///
    /// Going through `write_shard_with_limit` instead of the cache API is the
    /// point. `save_if_dirty` stamps every shard it writes with the running
    /// identity, so a stale entry seeded that way would land inside a
    /// current-identity envelope and only the per-entry checks could reject it.
    /// A predecessor's real cache is rejected one level earlier —
    /// `read_shard_with_limit` compares the envelope before it decodes anything
    /// — and that earlier level is what an upgrading user actually hits.
    fn seed_dsh_shards_at_version(
        transcripts: &[PathBuf],
        seeded_version: u32,
        marker: UnifiedMessage,
    ) {
        let identity = CacheIdentity::for_client(ClientId::Dsh);
        let seeded_identity = CacheIdentity {
            namespace: identity.namespace,
            parser_version: seeded_version,
        };
        let mut by_shard: HashMap<CacheShardKey, Vec<CachedSourceEntry>> = HashMap::new();
        for path in transcripts {
            let entry = CachedSourceEntry::new(
                seeded_identity,
                path,
                SourceFingerprint::from_path(path).expect("an installed transcript fingerprints"),
                vec![marker.clone()],
                Vec::new(),
                None,
            );
            by_shard
                .entry(CacheKey::from_entry(&entry).shard())
                .or_default()
                .push(entry);
        }
        let shard_root = cache_shard_dir().expect("a sandboxed shard directory");
        let expect_stale = seeded_version != identity.parser_version;
        for (shard_key, entries) in &by_shard {
            let path = shard_path(&shard_root, shard_key);
            ensure_cache_dir(path.parent().unwrap()).unwrap();
            write_shard_with_limit(&path, seeded_identity, entries, MAX_CACHE_SHARD_BYTES).unwrap();
            // Assert the precondition rather than assume it: a helper that
            // quietly wrote the wrong envelope would leave the scan with nothing
            // to reject (stale) or nothing to serve (current), and the test
            // would pass without running what it claims to cover.
            let status = read_shard(&path, identity);
            if expect_stale {
                assert!(
                    matches!(status, ShardReadStatus::Stale),
                    "a shard seeded at parser version {seeded_version} must read as stale \
                     under the running identity"
                );
            } else {
                assert!(
                    matches!(
                        status,
                        ShardReadStatus::Loaded(_) | ShardReadStatus::Migrated(_)
                    ),
                    "a shard seeded at the running parser version must read as current"
                );
            }
        }
    }

    /// The checked-in DSH fixtures, under `crates/tokscale-core/tests/fixtures`.
    /// Each holds a `sessions/` tree and an `expected.json` recording what the
    /// current parser reports and what the released predecessor reported.
    fn dsh_fixture_dir(name: &str) -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests")
            .join("fixtures")
            .join(name)
    }

    fn dsh_fixture_expectations(name: &str) -> serde_json::Value {
        let path = dsh_fixture_dir(name).join("expected.json");
        serde_json::from_str(
            &std::fs::read_to_string(&path)
                .unwrap_or_else(|error| panic!("{} is unreadable: {error}", path.display())),
        )
        .unwrap_or_else(|error| panic!("{} is not valid JSON: {error}", path.display()))
    }

    /// Copies a fixture's `sessions/` tree to `<source_home>/.dsh/sessions`,
    /// the root `ClientId::Dsh` resolves to for a scan that does not read
    /// environment roots, and returns every transcript it installed.
    fn install_dsh_fixture(source_home: &Path, name: &str) -> Vec<PathBuf> {
        let fixture_sessions = dsh_fixture_dir(name).join("sessions");
        let installed_root = source_home.join(".dsh").join("sessions");
        let mut transcripts = Vec::new();
        for entry in walkdir::WalkDir::new(&fixture_sessions) {
            let entry = entry.unwrap_or_else(|error| {
                panic!("{} is unreadable: {error}", fixture_sessions.display())
            });
            if !entry.file_type().is_file() {
                continue;
            }
            let relative = entry
                .path()
                .strip_prefix(&fixture_sessions)
                .expect("the walk stays under the fixture");
            let installed = installed_root.join(relative);
            std::fs::create_dir_all(installed.parent().unwrap()).unwrap();
            std::fs::copy(entry.path(), &installed).unwrap();
            transcripts.push(installed);
        }
        transcripts.sort();
        assert!(
            !transcripts.is_empty(),
            "fixture {name} installed no transcripts"
        );
        transcripts
    }

    /// One DSH transcript where the production scan looks for it.
    fn write_dsh_transcript(source_home: &Path, session_id: &str, body: &[u8]) -> PathBuf {
        let dir = source_home
            .join(".dsh")
            .join("sessions")
            .join("--test--")
            .join(session_id);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("session.jsonl");
        std::fs::write(&path, body).unwrap();
        path
    }

    /// Runs the production DSH lane the way `tokscale --json` does: one cached
    /// scan, no pricing service, no environment-provided scan roots.
    fn scan_dsh(source_home: &Path) -> Vec<UnifiedMessage> {
        crate::parse_all_messages_with_pricing_with_env_strategy(
            source_home.to_str().expect("UTF-8 fixture path"),
            &["dsh".to_owned()],
            None,
            false,
            &crate::scanner::ScannerSettings::default(),
        )
    }

    /// A scan's answer in the shape `expected.json` records: totals summed over
    /// the report entries, and one row per `client/provider/model`. Going
    /// through the real aggregation keeps the fixture graded on the figures a
    /// user reads rather than on a sum this test invented.
    fn dsh_report_json(messages: &[UnifiedMessage]) -> serde_json::Value {
        let entries =
            crate::aggregate_model_usage_entries(messages.to_vec(), &crate::GroupBy::ClientModel);
        let (input, output, cache_read, cache_write) = crate::model_report_token_totals(&entries);
        let mut models = serde_json::Map::new();
        for entry in &entries {
            models.insert(
                format!("{}/{}/{}", entry.client, entry.provider, entry.model),
                serde_json::json!({
                    "input": entry.input,
                    "output": entry.output,
                    "cacheRead": entry.cache_read,
                    "cacheWrite": entry.cache_write,
                    "reasoning": entry.reasoning,
                    "messageCount": entry.message_count,
                }),
            );
        }
        serde_json::json!({
            "totals": {
                "totalInput": input,
                "totalOutput": output,
                "totalCacheRead": cache_read,
                "totalCacheWrite": cache_write,
                "totalMessages": entries.iter().map(|entry| entry.message_count).sum::<i32>(),
            },
            "models": models,
        })
    }

    /// The predecessor-only seeding the existing gate uses: an unlabelled
    /// marker at a retired identity. Delegates to
    /// [`seed_dsh_shards_at_version`], which carries the rationale for writing
    /// the shard directly.
    fn seed_dsh_cache_at_version(transcripts: &[PathBuf], parser_version: u32) {
        seed_dsh_shards_at_version(transcripts, parser_version, cache_only_marker_row());
    }

    #[test]
    #[serial_test::serial]
    fn dsh_partial_rewrite_invalidates_cache_and_retries_until_complete() {
        let cache_home = TempDir::new().unwrap();
        let _cache_env = sandbox_cache_env(cache_home.path());
        let source_home = TempDir::new().unwrap();
        let row = concat!(
            r#"{"type":"assistant/message","time":1786669454772,"data":{"message":{"id":"m"},"usage":{"inputTokens":10,"outputTokens":20}}}"#,
            "\n"
        );
        let source = write_dsh_transcript(source_home.path(), "stream", row.as_bytes());
        let identity = CacheIdentity::for_client(ClientId::Dsh);
        let cold = scan_dsh(source_home.path());
        assert_eq!(cold.len(), 1);
        assert!(SourceMessageCache::load().get(identity, &source).is_some());
        assert_eq!(scan_dsh(source_home.path()), cold);

        // Retain a complete, newly changed first record before a torn frame.
        // Positive partial output must invalidate the former warm entry.
        let changed = row.replace("10", "11");
        let mut payload = zstd::encode_all(changed.as_bytes(), 1).unwrap();
        let last = zstd::encode_all(b"{\"type\":\"session\"}".as_slice(), 1).unwrap();
        payload.extend_from_slice(&last[..last.len() / 2]);
        std::fs::write(&source, payload).unwrap();
        for _ in 0..2 {
            let partial = scan_dsh(source_home.path());
            assert_eq!(partial.len(), 1);
            assert_eq!(partial[0].tokens.input, 11);
            assert!(SourceMessageCache::load().get(identity, &source).is_none());
        }

        std::fs::write(&source, zstd::encode_all(changed.as_bytes(), 1).unwrap()).unwrap();
        let repaired = scan_dsh(source_home.path());
        assert_eq!(repaired[0].tokens.input, 11);
        assert!(SourceMessageCache::load().get(identity, &source).is_some());
        assert_eq!(scan_dsh(source_home.path()), repaired);
    }

    #[test]
    #[serial_test::serial]
    fn dsh_v9_cached_prefix_is_reparsed_by_the_streaming_reader() {
        let cache_home = TempDir::new().unwrap();
        let _cache_env = sandbox_cache_env(cache_home.path());
        let source_home = TempDir::new().unwrap();
        let row = br#"{"type":"assistant/message","time":1786669454772,"data":{"message":{"id":"m"},"usage":{"inputTokens":10,"outputTokens":20}}}"#;
        let source = write_dsh_transcript(source_home.path(), "stream", row);
        seed_dsh_cache_at_version(std::slice::from_ref(&source), 9);
        let messages = scan_dsh(source_home.path());
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].tokens.total(), 30);
        assert_eq!(scan_dsh(source_home.path()), messages);
    }

    #[test]
    #[serial_test::serial]
    fn dsh_v7_shards_are_reparsed_with_generation_duration() {
        let temp_home = TempDir::new().unwrap();
        let _cache_env = sandbox_cache_env(temp_home.path());
        let source_home = TempDir::new().unwrap();
        let source = write_dsh_transcript(
            source_home.path(),
            "session-duration",
            br#"{"type":"session","id":"session-duration","createdAt":1,"cwd":"/work"}
{"type":"step/start","seq":1,"time":1786669450000,"data":{"turn":1,"step":1}}
{"type":"assistant/message","seq":2,"time":1786669451200,"data":{"turn":1,"step":1,"message":{"source":{"provider":"irix","model":"deepseek-v4-flash"}},"usage":{"inputTokens":130,"outputTokens":159}}}
"#,
        );
        let current_identity = CacheIdentity::for_client(ClientId::Dsh);
        assert_eq!(current_identity.parser_version, 10);
        let stale_identity = CacheIdentity {
            namespace: current_identity.namespace,
            parser_version: 7,
        };
        let fingerprint = SourceFingerprint::from_path(&source).unwrap();
        let stale_entry = CachedSourceEntry::new(
            stale_identity,
            &source,
            fingerprint.clone(),
            vec![UnifiedMessage::new(
                current_identity.namespace,
                "deepseek-v4-flash",
                "irix",
                "session-duration",
                1786669451200,
                crate::TokenBreakdown {
                    input: 130,
                    output: 159,
                    cache_read: 0,
                    cache_write: 0,
                    cache_write_1h: 0,
                    reasoning: 0,
                },
                0.0,
            )],
            Vec::new(),
            None,
        );
        let stale_path = cache_shard_path(current_identity, &source);
        ensure_cache_dir(stale_path.parent().unwrap()).unwrap();
        write_shard_with_limit(
            &stale_path,
            stale_identity,
            &[stale_entry],
            MAX_CACHE_SHARD_BYTES,
        )
        .unwrap();

        let scanned = scan_dsh(source_home.path());
        assert_eq!(scanned.len(), 1);
        assert_eq!(scanned[0].timestamp, 1786669450000);
        assert_eq!(scanned[0].duration_ms, Some(1_200));
        assert_eq!(
            SourceFingerprint::from_path(&source).unwrap(),
            fingerprint,
            "parser-version invalidation must not require a source rewrite"
        );

        let persisted = SourceMessageCache::load();
        let cached = persisted
            .get(current_identity, &source)
            .expect("the scan must persist the entry it reparsed");
        assert_eq!(cached.parser_version, 10);
        assert_eq!(cached.messages.len(), 1);
        assert_eq!(cached.messages[0].timestamp, 1786669450000);
        assert_eq!(cached.messages[0].duration_ms, Some(1_200));

        let warm = scan_dsh(source_home.path());
        assert_eq!(warm, scanned, "the warm scan must retain the rebuilt span");
    }

    #[test]
    #[serial_test::serial]
    fn dsh_v3_shards_are_reparsed_with_the_concrete_served_model() {
        let temp_home = TempDir::new().unwrap();
        let _cache_env = sandbox_cache_env(temp_home.path());
        let source_home = TempDir::new().unwrap();
        let source = write_dsh_transcript(
            source_home.path(),
            "session-served",
            br#"{"type":"session","id":"session-served","createdAt":1,"cwd":"/work"}
{"type":"assistant/message","seq":42,"time":1787122684043,"data":{"turn":1,"message":{"id":"m-served","source":{"kind":"model","provider":"zai-coding-cn","model":"glm-5.2","replayState":{"response":{"responseModel":"glm-5.3"}}}},"usage":{"inputTokens":8425,"outputTokens":207,"cacheReadTokens":576}}}
"#,
        );
        let current_identity = CacheIdentity::for_client(ClientId::Dsh);
        assert_eq!(current_identity.parser_version, 10);
        // Pinned at 3, the identity 4.14.0 cached under, rather than derived
        // from the running version: this is the row that release left on disk.
        let stale_identity = CacheIdentity {
            namespace: current_identity.namespace,
            parser_version: 3,
        };
        let fingerprint = SourceFingerprint::from_path(&source).unwrap();
        let stale_entry = CachedSourceEntry::new(
            stale_identity,
            &source,
            fingerprint.clone(),
            vec![UnifiedMessage::new(
                current_identity.namespace,
                "glm-5.2",
                "zai-coding-cn",
                "session-served",
                1787122684043,
                crate::TokenBreakdown {
                    input: 999,
                    output: 0,
                    cache_read: 0,
                    cache_write: 0,
                    cache_write_1h: 0,
                    reasoning: 0,
                },
                0.0,
            )],
            Vec::new(),
            None,
        );
        let stale_path = cache_shard_path(current_identity, &source);
        ensure_cache_dir(stale_path.parent().unwrap()).unwrap();
        write_shard_with_limit(
            &stale_path,
            stale_identity,
            &[stale_entry],
            MAX_CACHE_SHARD_BYTES,
        )
        .unwrap();

        // The scan performs the repair. Parsing and re-inserting here instead
        // would prove the test can rebuild a cache, not that the application
        // does -- which is the whole claim under test.
        let scanned = scan_dsh(source_home.path());
        assert_eq!(scanned.len(), 1);
        assert_eq!(
            scanned[0].model_id, "glm-5.3",
            "usage must land on the model the provider served, not the one requested"
        );
        assert_ne!(scanned[0].tokens.input, 999);
        assert_eq!(
            SourceFingerprint::from_path(&source).unwrap(),
            fingerprint,
            "parser-version invalidation must not require a source rewrite"
        );

        let persisted = SourceMessageCache::load();
        let cached = persisted
            .get(current_identity, &source)
            .expect("the scan must persist the entry it reparsed");
        assert_eq!(cached.parser_version, 10);
        assert_eq!(cached.messages.len(), 1);
        assert_eq!(cached.messages[0].model_id, "glm-5.3");

        let warm = scan_dsh(source_home.path());
        assert_eq!(
            dsh_report_json(&warm),
            dsh_report_json(&scanned),
            "the warm scan must agree with the cold one that rebuilt the cache"
        );
        assert_eq!(warm[0].model_id, "glm-5.3");
    }

    #[test]
    #[serial_test::serial]
    fn dsh_v4_shards_are_reparsed_with_global_compaction_identity() {
        let temp_home = TempDir::new().unwrap();
        let _cache_env = sandbox_cache_env(temp_home.path());
        let source_home = TempDir::new().unwrap();
        let source = write_dsh_transcript(
            source_home.path(),
            "session-summary",
            br#"{"type":"session","id":"session-summary","createdAt":1,"cwd":"/work"}
{"type":"compaction/summary","seq":4,"time":1786669450002,"data":{"compactionId":"compact-global","message":{"source":{"provider":"p","model":"m"}},"usage":{"inputTokens":10,"outputTokens":20}}}
"#,
        );
        let current_identity = CacheIdentity::for_client(ClientId::Dsh);
        assert_eq!(current_identity.parser_version, 10);
        // Pinned at 4, the identity 4.15.0 cached under; see the v3 test.
        let stale_identity = CacheIdentity {
            namespace: current_identity.namespace,
            parser_version: 4,
        };
        let fingerprint = SourceFingerprint::from_path(&source).unwrap();
        let mut stale_message = UnifiedMessage::new(
            current_identity.namespace,
            "m",
            "p",
            "session-summary",
            1786669450002,
            crate::TokenBreakdown {
                input: 10,
                output: 20,
                cache_read: 0,
                cache_write: 0,
                cache_write_1h: 0,
                reasoning: 0,
            },
            0.0,
        );
        stale_message.dedup_key =
            Some("dsh:summary:seq:4:1786669450002:p:m:10:20:0:0:0".to_string());
        let stale_entry = CachedSourceEntry::new(
            stale_identity,
            &source,
            fingerprint.clone(),
            vec![stale_message],
            Vec::new(),
            None,
        );
        let stale_path = cache_shard_path(current_identity, &source);
        ensure_cache_dir(stale_path.parent().unwrap()).unwrap();
        write_shard_with_limit(
            &stale_path,
            stale_identity,
            &[stale_entry],
            MAX_CACHE_SHARD_BYTES,
        )
        .unwrap();

        let scanned = scan_dsh(source_home.path());
        assert_eq!(scanned.len(), 1);
        assert_eq!(
            scanned[0].dedup_key.as_deref(),
            Some("dsh:summary:cmp:compact-global:1786669450002:p:m:10:20:0:0:0"),
            "a released v4 seq-keyed row must not survive the parser change"
        );
        assert_eq!(
            SourceFingerprint::from_path(&source).unwrap(),
            fingerprint,
            "parser-version invalidation must not require a source rewrite"
        );

        let persisted = SourceMessageCache::load();
        let cached = persisted
            .get(current_identity, &source)
            .expect("the scan must persist the entry it reparsed");
        assert_eq!(cached.parser_version, 10);
        assert_eq!(cached.messages, scanned);

        let warm = scan_dsh(source_home.path());
        assert_eq!(warm, scanned);
    }

    /// The comparison the released-binary gate existed for, run in process.
    ///
    /// Each fixture's `expected.json` freezes two figures: what the current
    /// parser reports, and what a published predecessor reported (4.14.0 for
    /// served-model attribution, 4.15.0 for compactionId keying). The
    /// predecessor's half is evidence about an implementation this tree no
    /// longer contains, which is what made it worth recording -- a scan that
    /// served a predecessor's cache rows would report the predecessor's figure,
    /// and the two differ in exactly the way each fixture was built to expose.
    ///
    /// Seeding the rows is the part that used to need the second binary on
    /// disk. What it cannot reproduce is that binary's per-file row layout, so
    /// the seeded rows are markers instead: a report carrying one is a report
    /// served from a retired cache, which is the failure being graded.
    ///
    /// This is also the assertion that fails on the *next* DSH parser change
    /// shipped without a version bump. Both halves of a same-version round trip
    /// would move together and stay green; `expected.json` does not move unless
    /// someone edits it, so a semantics change lands as a diff against the
    /// frozen figure. Refreshing that figure is the deliberate act of
    /// re-recording a baseline, not a snapshot update.
    #[test]
    #[serial_test::serial]
    fn dsh_predecessor_caches_are_rejected_and_rebuilt_by_the_production_scan() {
        // Pinned, not derived from the running version: these are the two
        // identities DSH actually shipped. A bump to 6 must leave them at 3 and
        // 4 rather than silently following it and grading nothing.
        for (fixture, predecessor_version) in [("dsh-served-model", 3u32), ("dsh-seq-key", 4)] {
            let temp_home = TempDir::new().unwrap();
            let _cache_env = sandbox_cache_env(temp_home.path());
            let source_home = TempDir::new().unwrap();
            let transcripts = install_dsh_fixture(source_home.path(), fixture);
            let expected = dsh_fixture_expectations(fixture);
            let current_identity = CacheIdentity::for_client(ClientId::Dsh);

            let pinned_key = predecessor_version.to_string();
            assert!(
                current_identity.parser_version > predecessor_version,
                "{fixture}: the pinned predecessor must stay behind the running parser"
            );
            let recorded: Vec<&String> = expected["predecessors"]
                .as_object()
                .unwrap()
                .keys()
                .collect();
            assert_eq!(
                recorded,
                vec![&pinned_key],
                "{fixture}: expected.json must record exactly the pinned predecessor"
            );
            assert_ne!(
                expected["predecessors"][pinned_key.as_str()],
                expected["current"],
                "{fixture}: a baseline that reports what the current parser reports cannot \
                 grade the change it was recorded for"
            );

            seed_dsh_cache_at_version(&transcripts, predecessor_version);

            let rebuilt = scan_dsh(source_home.path());
            assert_eq!(
                dsh_report_json(&rebuilt),
                expected["current"],
                "{fixture}: a cache the predecessor wrote must be reparsed, not served"
            );
            assert!(
                !report_carries_the_cache_marker(&rebuilt),
                "{fixture}: a row from the retired cache reached the report"
            );

            // The repair has to land on disk, not just in this scan's memory:
            // an upgrading user runs the binary once and the next run is warm.
            let persisted = SourceMessageCache::load();
            for path in &transcripts {
                let entry = persisted
                    .get(current_identity, path)
                    .unwrap_or_else(|| panic!("{fixture}: {} was not re-cached", path.display()));
                assert_eq!(
                    entry.parser_version, current_identity.parser_version,
                    "{fixture}: the rebuilt entry must carry the running identity"
                );
                assert!(!report_carries_the_cache_marker(&entry.messages));
            }

            let warm = scan_dsh(source_home.path());
            assert_eq!(
                dsh_report_json(&warm),
                expected["current"],
                "{fixture}: the warm scan after a migration must agree with the cold one"
            );
        }
    }

    /// The half of the gate the predecessor test cannot cover: a cache this
    /// build wrote, under the identity this build runs, must be *served*.
    /// Rejecting a retired identity and discarding every valid entry look
    /// identical from a report alone, and the second is a full reparse on every
    /// run.
    ///
    /// Inferring this from a binary's stdout took the shell gate a canary
    /// transcript planted outside the fingerprint's sample windows and edited
    /// in place after the release cached it. In process the cached rows are
    /// directly editable, so the proof is a row no transcript contains.
    #[test]
    #[serial_test::serial]
    fn dsh_cache_rows_are_served_while_the_parser_identity_matches() {
        let temp_home = TempDir::new().unwrap();
        let _cache_env = sandbox_cache_env(temp_home.path());
        let source_home = TempDir::new().unwrap();
        let transcripts = install_dsh_fixture(source_home.path(), "dsh-seq-key");
        let identity = CacheIdentity::for_client(ClientId::Dsh);

        let cold = scan_dsh(source_home.path());
        assert!(!cold.is_empty(), "the fixture must parse");
        assert!(!report_carries_the_cache_marker(&cold));

        // Same identity, same fingerprints, different payloads: the only route
        // into the next report is the cache.
        let mut cache = SourceMessageCache::load();
        for path in &transcripts {
            let entry = cache
                .get(identity, path)
                .unwrap_or_else(|| panic!("{} was not cached by the cold scan", path.display()));
            cache.insert(CachedSourceEntry::new(
                identity,
                path,
                entry.fingerprint.clone(),
                vec![cache_only_marker_row()],
                Vec::new(),
                None,
            ));
        }
        cache.save_if_dirty();

        let warm = scan_dsh(source_home.path());
        assert!(
            report_carries_the_cache_marker(&warm),
            "a cache written under the running parser identity must be served, not reparsed"
        );
        assert_eq!(
            warm.iter()
                .filter(|message| message.session_id.contains(DSH_CACHE_MARKER))
                .count(),
            transcripts.len(),
            "every cached transcript must be served from the cache"
        );
    }

    /// One cache, two shards, opposite identities, loaded together.
    ///
    /// [`dsh_predecessor_caches_are_rejected_and_rebuilt_by_the_production_scan`]
    /// seeds every transcript at one predecessor version per run, so the cache
    /// under test is uniform: every shard is stale, and the totals it grades
    /// are the sum of shards that all took the same path. A load or rewrite bug
    /// that mishandles *one* stale shard while the rest are current has nothing
    /// failing it there -- the current shards pad the aggregate back to
    /// plausible. This pairs the two states in a single load and grades each
    /// shard on its own outcome rather than on the total they add to.
    ///
    /// The stale side is the `dsh-seq-key` fixture seeded at parser version 6,
    /// the immediate predecessor of the running generation (Dsh was bumped
    /// 5 -> 7 by the embedded-attempt accounting fix, so its newest retired
    /// identity is 6): reparsing it has a known-correct answer
    /// (its `current` figures) that differs from what a served predecessor row
    /// would report, so a shard that is wrongly served is caught by the number,
    /// not just by the marker. The current side is a served canary: a fixture's
    /// own shard cannot be pinned under a random temp root, and this side only
    /// has to prove "a valid shard is served, not reparsed", so it is a
    /// transcript placed in a shard searched to be disjoint from the stale ones
    /// -- which also makes the two seedings write separate shard files instead
    /// of one clobbering the other.
    ///
    /// Per-shard markers carry a label, so a bug that serves the stale shard
    /// surfaces the `stale` marker specifically while the intended service of
    /// the current shard surfaces the `served` one; the two are told apart
    /// rather than merged. The assertions cover both the report and the cache
    /// left on disk: the stale shard must be absent from the report, reparsed
    /// to the current figures, and its entry rewritten to the running identity;
    /// the current shard must be served, its entry left under the running
    /// identity. The last of those is the one a fresh parse cannot fake -- a
    /// rewrite-path regression that reparses correctly but never persists would
    /// pass every report assertion and fail only here.
    #[test]
    #[serial_test::serial]
    fn dsh_mixed_stale_and_current_shards_are_each_handled_on_their_own_identity() {
        let temp_home = TempDir::new().unwrap();
        let _cache_env = sandbox_cache_env(temp_home.path());
        let source_home = TempDir::new().unwrap();
        let current_identity = CacheIdentity::for_client(ClientId::Dsh);

        // The stale side: a real fixture whose reparse answer is recorded, so a
        // served shard is caught by a wrong figure and not only by the marker.
        let stale_transcripts = install_dsh_fixture(source_home.path(), "dsh-seq-key");
        let expected = dsh_fixture_expectations("dsh-seq-key");

        // The current side: a transcript in a shard none of the stale
        // transcripts occupy. Shard identity is version-independent (it hashes
        // the namespace and path, not the parser version), so a shard chosen
        // disjoint here stays disjoint after the stale side is reparsed.
        let stale_shards: HashSet<CacheShardKey> = stale_transcripts
            .iter()
            .map(|path| CacheKey::new(current_identity, path).shard())
            .collect();
        let served_path = (0..CACHE_SHARD_COUNT * 4)
            .map(|index| {
                source_home
                    .path()
                    .join(".dsh")
                    .join("sessions")
                    .join("--served--")
                    .join(format!("canary-{index}"))
                    .join("session.jsonl")
            })
            .find(|candidate| {
                !stale_shards.contains(&CacheKey::new(current_identity, candidate).shard())
            })
            .expect("a served shard distinct from every stale shard");
        std::fs::create_dir_all(served_path.parent().unwrap()).unwrap();
        std::fs::write(
            &served_path,
            br#"{"type":"session","id":"canary","createdAt":1,"cwd":"/work"}
{"type":"assistant/message","seq":1,"time":1787000000000,"data":{"turn":1,"message":{"id":"m-canary","source":{"kind":"model","provider":"canary-provider","model":"canary-model"}},"usage":{"inputTokens":1,"outputTokens":1}}}
"#,
        )
        .unwrap();

        seed_dsh_shards_at_version(&stale_transcripts, 6, named_marker_row("stale"));
        seed_dsh_shards_at_version(
            std::slice::from_ref(&served_path),
            current_identity.parser_version,
            named_marker_row("served"),
        );

        let report = scan_dsh(source_home.path());

        // The stale shard: reparsed, so its marker never reaches the report.
        assert!(
            !report_carries_marker_labelled(&report, "stale"),
            "the stale shard was served rather than reparsed"
        );
        // The current shard: served, so its marker does.
        assert!(
            report_carries_marker_labelled(&report, "served"),
            "the current shard was reparsed rather than served"
        );

        // The reparsed stale shard reports the current figures, not the
        // predecessor's -- the correctness the marker alone cannot show. The
        // served marker row is the only non-fixture row, so dropping it leaves
        // exactly what the stale side reparsed to.
        let reparsed_only: Vec<UnifiedMessage> = report
            .iter()
            .filter(|message| {
                !report_carries_marker_labelled(std::slice::from_ref(*message), "served")
            })
            .cloned()
            .collect();
        assert_eq!(
            dsh_report_json(&reparsed_only),
            expected["current"],
            "the reparsed stale shard must report the current figures, not the predecessor's"
        );

        // The totals are the two shards added: the stale side's reparsed
        // current figures plus the one served marker row. A stale shard served
        // instead of reparsed, or a current shard reparsed instead of served,
        // moves this sum.
        let marker = named_marker_row("served");
        let seq = &expected["current"]["totals"];
        let grand = &dsh_report_json(&report)["totals"];
        assert_eq!(
            grand["totalInput"].as_i64().unwrap(),
            seq["totalInput"].as_i64().unwrap() + marker.tokens.input,
        );
        assert_eq!(
            grand["totalOutput"].as_i64().unwrap(),
            seq["totalOutput"].as_i64().unwrap() + marker.tokens.output,
        );
        assert_eq!(
            grand["totalCacheRead"].as_i64().unwrap(),
            seq["totalCacheRead"].as_i64().unwrap() + marker.tokens.cache_read,
        );
        assert_eq!(
            grand["totalCacheWrite"].as_i64().unwrap(),
            seq["totalCacheWrite"].as_i64().unwrap() + marker.tokens.cache_write,
        );

        // The repair is persisted, not just reflected in this scan. Every stale
        // transcript's entry must now carry the running identity with its
        // marker gone -- the assertion a correct reparse that never rewrote the
        // shard would fail while passing every report check above.
        let persisted = SourceMessageCache::load();
        for path in &stale_transcripts {
            let entry = persisted
                .get(current_identity, path)
                .unwrap_or_else(|| panic!("{} was not re-cached", path.display()));
            assert_eq!(
                entry.parser_version, current_identity.parser_version,
                "the rebuilt stale entry must carry the running identity"
            );
            assert!(
                !report_carries_marker_labelled(&entry.messages, "stale"),
                "the stale shard's cache entry still carries its marker after the scan"
            );
        }

        // The served shard was left as it was: still the running identity,
        // still the marker. Rewriting a shard whose identity already matched
        // would be a needless reparse this asserts against.
        let served_entry = persisted
            .get(current_identity, &served_path)
            .expect("the served transcript is missing from the cache");
        assert_eq!(served_entry.parser_version, current_identity.parser_version);
        assert!(
            report_carries_marker_labelled(&served_entry.messages, "served"),
            "the served shard's cache entry was rewritten though its identity matched"
        );
    }

    #[test]
    fn test_micode_parser_version_invalidates_rows_without_cost_provenance() {
        assert_eq!(parser_version(ClientId::MiMoCode), 6);
        assert_eq!(parser_version(ClientId::MiMoDesktop), 6);
    }

    #[test]
    fn test_muse_parser_version_invalidates_stale_provider_metadata_after_reset() {
        assert_eq!(parser_version(ClientId::Muse), 3);
    }

    #[test]
    fn test_vibe_parser_version() {
        assert_eq!(parser_version(ClientId::Vibe), 5);
    }

    #[test]
    fn test_bb_parser_version() {
        assert_eq!(parser_version(ClientId::Bb), 3);
    }

    #[test]
    fn test_commandcode_parser_version() {
        assert_eq!(parser_version(ClientId::CommandCode), 2);
    }

    #[test]
    fn test_qoder_parser_version() {
        assert_eq!(parser_version(ClientId::Qoder), 6);
    }

    #[test]
    #[serial_test::serial]
    fn test_qoder_v5_shard_invalidates_and_reparses_to_v6() {
        let cache_home = TempDir::new().unwrap();
        let source_home = TempDir::new().unwrap();
        let _cache_env = sandbox_cache_env(cache_home.path());
        let qoder_proj = source_home
            .path()
            .join(".qoder")
            .join("projects")
            .join("sample-project");
        std::fs::create_dir_all(&qoder_proj).unwrap();
        let source = qoder_proj.join("sess-test.jsonl");

        std::fs::write(
            &source,
            concat!(
                r#"{"type":"user","uuid":"u-1","sessionId":"sess-test","cwd":"/work/sample-project","timestamp":"2026-11-07T10:00:00.000Z","message":{"role":"user","content":"Hello"}}"#,
                "\n",
                r#"{"type":"assistant","uuid":"a-1","sessionId":"sess-test","cwd":"/work/sample-project","timestamp":"2026-11-07T10:00:02.000Z","message":{"id":"msg_01","role":"assistant","model":"qmodel_preview","stop_reason":"end_turn","content":[{"type":"text","text":"Hi!"}],"usage":{"context_usage_ratio":0.006,"input_tokens":1200,"output_tokens":300,"cache_read_input_tokens":500,"cache_creation_input_tokens":100}}}"#,
                "\n"
            ),
        )
        .unwrap();

        let current_identity = CacheIdentity::for_client(ClientId::Qoder);
        assert_eq!(current_identity.parser_version, 6);
        let stale_identity = CacheIdentity {
            namespace: current_identity.namespace,
            parser_version: 5,
        };
        let fingerprint = SourceFingerprint::from_path(&source).unwrap();
        let stale_message = UnifiedMessage::new(
            "qoder",
            "qwen3-coder",
            "qwen",
            "sess-test",
            1000,
            crate::TokenBreakdown {
                input: 1200,
                output: 300,
                cache_read: 500,
                cache_write: 100,
                ..Default::default()
            },
            0.0,
        );
        let stale_entry = CachedSourceEntry::new(
            stale_identity,
            &source,
            fingerprint.clone(),
            vec![stale_message],
            Vec::new(),
            None,
        );
        let stale_path = cache_shard_path(current_identity, &source);
        ensure_cache_dir(stale_path.parent().unwrap()).unwrap();
        write_shard_with_limit(
            &stale_path,
            stale_identity,
            &[stale_entry],
            MAX_CACHE_SHARD_BYTES,
        )
        .unwrap();

        let initial_cache = SourceMessageCache::load();
        assert!(
            initial_cache.get(current_identity, &source).is_none(),
            "stale v5 entry must not match v6 lookup identity"
        );

        let messages = crate::parse_all_messages_with_pricing_with_env_strategy(
            source_home.path().to_str().unwrap(),
            &["qoder".to_string()],
            None,
            false,
            &crate::scanner::ScannerSettings::default(),
        );
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].model_id, "qmodel_preview");
        assert_eq!(messages[0].tokens.input, 700);
        assert_eq!(messages[0].tokens.output, 300);
        assert_ne!(messages[0].model_id, "qwen3-coder");

        let cache = SourceMessageCache::load();
        let rebuilt = cache
            .get(current_identity, &source)
            .expect("the v6 parse must replace the stale v5 row");
        assert_eq!(rebuilt.parser_version, 6);
        assert_eq!(rebuilt.messages.len(), 1);
        assert_eq!(rebuilt.messages[0].tokens.input, 700);
        assert_eq!(rebuilt.messages[0].model_id, "qmodel_preview");
    }

    #[test]
    #[serial_test::serial]
    fn test_qoder_migration_ledger_invalidates_warm_cache() {
        let cache_home = TempDir::new().unwrap();
        let source_home = TempDir::new().unwrap();
        let _cache_env = sandbox_cache_env(cache_home.path());
        let qoder_proj = source_home
            .path()
            .join(".qoder")
            .join("projects")
            .join("sample-project");
        std::fs::create_dir_all(&qoder_proj).unwrap();
        let source_a = qoder_proj.join("sess-import-a.jsonl");
        let source_b = qoder_proj.join("sess-import-b.jsonl");
        let prompt = "x".repeat(400);
        for (path, sid, mid) in [
            (&source_a, "sess-import-a", "msg_a"),
            (&source_b, "sess-import-b", "msg_b"),
        ] {
            std::fs::write(
                path,
                format!(
                    concat!(
                        r#"{{"type":"user","uuid":"u1","sessionId":"{sid}","timestamp":"2026-11-20T10:00:00.000Z","message":{{"role":"user","content":"{prompt}"}}}}"#, "\n",
                        r#"{{"type":"assistant","uuid":"a1","sessionId":"{sid}","entrypoint":"cli","timestamp":"2026-11-20T10:00:02.000Z","message":{{"id":"{mid}","role":"assistant","model":"auto","content":[{{"type":"text","text":"done"}}]}}}}"#, "\n"
                    ),
                    sid = sid,
                    mid = mid,
                    prompt = prompt,
                ),
            )
            .unwrap();
        }

        let parse = || {
            crate::parse_all_messages_with_pricing_with_env_strategy(
                source_home.path().to_str().unwrap(),
                &["qoder".to_string()],
                None,
                false,
                &crate::scanner::ScannerSettings::default(),
            )
        };

        // Warm the cache before any migration ledger exists: both files are estimated.
        let initial = parse();
        assert_eq!(initial.len(), 2);

        // Create sessionMigration.sqlite marking only sess-import-a as imported from Codex.
        let ledger_db = source_home
            .path()
            .join("Library/Application Support/com.qoder.app.stable/sessionMigration.sqlite");
        std::fs::create_dir_all(ledger_db.parent().unwrap()).unwrap();
        let conn = rusqlite::Connection::open(&ledger_db).unwrap();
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
        conn.execute(
            "INSERT INTO migration_ledger VALUES ('codex', 'c-a', 'sess-import-a', ?1, 1795478400000, 'imported', 2)",
            rusqlite::params![source_a.to_string_lossy().as_ref()],
        )
        .unwrap();

        let after_first_import = parse();
        assert_eq!(after_first_import.len(), 1);
        assert_eq!(after_first_import[0].session_id.as_ref(), "sess-import-b");

        // Update sessionMigration.sqlite to also mark sess-import-b without touching the JSONL.
        conn.execute(
            "INSERT INTO migration_ledger VALUES ('codex', 'c-b', 'sess-import-b', ?1, 1795478400000, 'imported', 2)",
            rusqlite::params![source_b.to_string_lossy().as_ref()],
        )
        .unwrap();
        drop(conn);

        let after_second_import = parse();
        assert!(
            after_second_import.is_empty(),
            "updating sessionMigration.sqlite must invalidate cached Qoder entries"
        );
    }

    #[test]
    #[serial_test::serial]
    fn test_qoder_locked_migration_ledger_does_not_poison_warm_cache() {
        let cache_home = TempDir::new().unwrap();
        let source_home = TempDir::new().unwrap();
        let _cache_env = sandbox_cache_env(cache_home.path());
        let qoder_proj = source_home
            .path()
            .join(".qoder")
            .join("projects")
            .join("sample-project");
        std::fs::create_dir_all(&qoder_proj).unwrap();
        let source = qoder_proj.join("sess-locked.jsonl");
        let prompt = "x".repeat(400);
        std::fs::write(
            &source,
            format!(
                concat!(
                    r#"{{"type":"user","uuid":"u1","sessionId":"sess-locked","timestamp":"2026-11-20T10:00:00.000Z","message":{{"role":"user","content":"{prompt}"}}}}"#, "\n",
                    r#"{{"type":"assistant","uuid":"a1","sessionId":"sess-locked","entrypoint":"cli","timestamp":"2026-11-20T10:00:02.000Z","message":{{"id":"msg_locked","role":"assistant","model":"auto","content":[{{"type":"text","text":"done"}}]}}}}"#, "\n"
                ),
                prompt = prompt,
            ),
        )
        .unwrap();

        let ledger_db = source_home
            .path()
            .join("Library/Application Support/com.qoder.app.stable/sessionMigration.sqlite");
        std::fs::create_dir_all(ledger_db.parent().unwrap()).unwrap();
        let lock_conn = rusqlite::Connection::open(&ledger_db).unwrap();
        lock_conn
            .execute_batch(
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
        lock_conn
            .execute(
                "INSERT INTO migration_ledger VALUES ('codex', 'c-lock', 'sess-locked', ?1, 1795478400000, 'imported', 2)",
                rusqlite::params![source.to_string_lossy().as_ref()],
            )
            .unwrap();

        // Hold an exclusive lock so the first scan fails to read migration_ledger.
        lock_conn.execute_batch("BEGIN EXCLUSIVE").unwrap();
        let parse = || {
            crate::parse_all_messages_with_pricing_with_env_strategy(
                source_home.path().to_str().unwrap(),
                &["qoder".to_string()],
                None,
                false,
                &crate::scanner::ScannerSettings::default(),
            )
        };
        let while_locked = parse();
        assert_eq!(while_locked.len(), 1);

        // Release lock without mutating the DB or JSONL: because the failed read
        // was marked uncacheable, the very next scan re-reads the ledger and drops it.
        lock_conn.execute_batch("ROLLBACK").unwrap();
        drop(lock_conn);

        let after_unlock = parse();
        assert!(
            after_unlock.is_empty(),
            "releasing a transient SQLite lock must let the next scan suppress the import without stale cache poisoning"
        );
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn test_qoder_symlinked_migration_ledger_wal_commit_invalidates_warm_cache() {
        let cache_home = TempDir::new().unwrap();
        let source_home = TempDir::new().unwrap();
        let external_dir = TempDir::new().unwrap();
        let _cache_env = sandbox_cache_env(cache_home.path());
        let qoder_proj = source_home
            .path()
            .join(".qoder")
            .join("projects")
            .join("sample-project");
        std::fs::create_dir_all(&qoder_proj).unwrap();
        let source = qoder_proj.join("sess-wal.jsonl");
        let prompt = "x".repeat(400);
        std::fs::write(
            &source,
            format!(
                concat!(
                    r#"{{"type":"user","uuid":"u1","sessionId":"sess-wal","timestamp":"2026-11-20T10:00:00.000Z","message":{{"role":"user","content":"{prompt}"}}}}"#, "\n",
                    r#"{{"type":"assistant","uuid":"a1","sessionId":"sess-wal","entrypoint":"cli","timestamp":"2026-11-20T10:00:02.000Z","message":{{"id":"msg_wal","role":"assistant","model":"auto","content":[{{"type":"text","text":"done"}}]}}}}"#, "\n"
                ),
                prompt = prompt,
            ),
        )
        .unwrap();

        let real_db = external_dir.path().join("real-migration.sqlite");
        let conn = rusqlite::Connection::open(&real_db).unwrap();
        conn.execute_batch(
            r#"
            PRAGMA journal_mode = WAL;
            PRAGMA wal_autocheckpoint = 0;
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

        let link_db = source_home
            .path()
            .join("Library/Application Support/com.qoder.app.stable/sessionMigration.sqlite");
        std::fs::create_dir_all(link_db.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(&real_db, &link_db).unwrap();

        let parse = || {
            crate::parse_all_messages_with_pricing_with_env_strategy(
                source_home.path().to_str().unwrap(),
                &["qoder".to_string()],
                None,
                false,
                &crate::scanner::ScannerSettings::default(),
            )
        };

        // Warm cache while ledger is empty.
        assert_eq!(parse().len(), 1);

        // Commit a new row into the real DB's WAL without checkpointing the main DB file.
        conn.execute(
            "INSERT INTO migration_ledger VALUES ('codex', 'c-wal', 'sess-wal', ?1, 1795478400000, 'imported', 2)",
            rusqlite::params![source.to_string_lossy().as_ref()],
        )
        .unwrap();

        let after_wal_commit = parse();
        assert!(
            after_wal_commit.is_empty(),
            "WAL commit on a symlinked migration ledger must invalidate the warm cache"
        );
        drop(conn);
    }

    #[test]
    #[serial_test::serial]
    fn test_qoder_meta_sidecar_invalidates_warm_cache() {
        let cache_home = TempDir::new().unwrap();
        let source_home = TempDir::new().unwrap();
        let _cache_env = sandbox_cache_env(cache_home.path());
        let subagents_dir = source_home
            .path()
            .join(".qoder")
            .join("projects")
            .join("sample-project")
            .join("sess-main")
            .join("subagents");
        std::fs::create_dir_all(&subagents_dir).unwrap();
        let source = subagents_dir.join("agent-abc123.jsonl");
        let meta = subagents_dir.join("agent-abc123.meta.json");
        std::fs::write(
            &source,
            r#"{"type":"assistant","isSidechain":true,"sessionId":"sess-main","agentId":"abc123","timestamp":"2026-11-07T11:00:00.000Z","message":{"id":"msg_sub_1","model":"deepseek-v3","usage":{"input_tokens":500,"output_tokens":200}}}"#,
        )
        .unwrap();

        let parse = || {
            crate::parse_all_messages_with_pricing_with_env_strategy(
                source_home.path().to_str().unwrap(),
                &["qoder".to_string()],
                None,
                false,
                &crate::scanner::ScannerSettings::default(),
            )
        };

        let initial = parse();
        assert_eq!(initial.len(), 1);
        assert_eq!(initial[0].agent.as_deref(), Some("Abc123"));

        std::fs::write(&meta, r#"{"agentType":"code-reviewer"}"#).unwrap();
        let added = parse();
        assert_eq!(added.len(), 1);
        assert_eq!(added[0].agent.as_deref(), Some("Code Reviewer"));

        std::fs::write(&meta, r#"{"agentType":"security-reviewer"}"#).unwrap();
        let edited = parse();
        assert_eq!(edited.len(), 1);
        assert_eq!(edited[0].agent.as_deref(), Some("Security Reviewer"));
    }

    #[test]
    #[serial_test::serial]
    fn test_bb_stale_shards_invalidate_and_reparse() {
        let cache_home = TempDir::new().unwrap();
        let source_home = TempDir::new().unwrap();
        let _cache_env = sandbox_cache_env(cache_home.path());
        let bb_dir = source_home.path().join(".bb");
        std::fs::create_dir_all(&bb_dir).unwrap();
        let source = bb_dir.join("bb.db");

        let conn = rusqlite::Connection::open(&source).unwrap();
        conn.execute_batch(
            r#"
            CREATE TABLE threads (
                id TEXT PRIMARY KEY NOT NULL,
                project_id TEXT,
                provider_id TEXT NOT NULL,
                model_override TEXT,
                title TEXT,
                parent_thread_id TEXT,
                created_at INTEGER NOT NULL
            );
            CREATE TABLE projects (
                id TEXT PRIMARY KEY NOT NULL,
                name TEXT NOT NULL
            );
            CREATE TABLE events (
                id TEXT PRIMARY KEY NOT NULL,
                thread_id TEXT NOT NULL,
                turn_id TEXT,
                sequence INTEGER NOT NULL,
                type TEXT NOT NULL,
                data TEXT NOT NULL,
                created_at INTEGER NOT NULL
            );
            INSERT INTO threads (id, project_id, provider_id, model_override, title, parent_thread_id, created_at)
            VALUES ('thr_test', NULL, 'claude-code', 'claude-3-7-sonnet', 'Test', NULL, 1000);
            INSERT INTO events (id, thread_id, turn_id, sequence, type, data, created_at)
            VALUES ('evt_1', 'thr_test', 'turn_1', 1, 'thread/tokenUsage/updated',
                    '{"tokenUsage":{"last":{"totalTokens":1200,"inputTokens":1000,"outputTokens":200}}}', 1100);
            "#,
        )
        .unwrap();
        drop(conn);

        // v1 predates fork dedup; v2 predates the provider identity in the
        // dedup key, without which a mirrored row cannot yield to the
        // provider's own record.
        for stale_version in [1, 2] {
            let current_identity = CacheIdentity::for_client(ClientId::Bb);
            let stale_identity = CacheIdentity {
                namespace: current_identity.namespace,
                parser_version: stale_version,
            };
            let fingerprint = SourceFingerprint::from_path(&source).unwrap();
            let stale_message = UnifiedMessage::new(
                "bb",
                "stale-model",
                "stale-provider",
                "thr_test",
                1000,
                crate::TokenBreakdown {
                    input: 9999,
                    output: 9999,
                    ..Default::default()
                },
                0.0,
            );
            let stale_entry = CachedSourceEntry::new(
                stale_identity,
                &source,
                fingerprint.clone(),
                vec![stale_message],
                Vec::new(),
                None,
            );
            let stale_path = cache_shard_path(current_identity, &source);
            ensure_cache_dir(stale_path.parent().unwrap()).unwrap();
            write_shard_with_limit(
                &stale_path,
                stale_identity,
                &[stale_entry],
                MAX_CACHE_SHARD_BYTES,
            )
            .unwrap();

            let messages = crate::parse_all_messages_with_pricing_with_env_strategy(
                source_home.path().to_str().unwrap(),
                &["bb".to_string()],
                None,
                false,
                &crate::scanner::ScannerSettings::default(),
            );
            assert_eq!(messages.len(), 1);
            assert_eq!(messages[0].model_id, "claude-3-7-sonnet");
            assert_eq!(messages[0].tokens.input, 1000);
            assert_eq!(messages[0].tokens.output, 200);

            let cache = SourceMessageCache::load();
            let rebuilt = cache
                .get(current_identity, &source)
                .expect("the current parse must replace the stale row");
            assert_eq!(rebuilt.parser_version, 3);
        }
    }

    /// Rewrite the Claude shard holding `source` in the v13 envelope, which
    /// has no entry uuids: what every cache written before them holds.
    fn downgrade_claude_shard_to_v13(source: &Path) {
        let identity = CacheIdentity::for_client(ClientId::Claude);
        let shard = cache_shard_path(identity, source);
        let mut envelope: CachedShardEnvelope = bincode::options()
            .deserialize(&fs::read(&shard).unwrap())
            .unwrap();
        assert_eq!(envelope.format_version, CLAUDE_CACHE_FORMAT_VERSION);
        let entries: Vec<(
            CachedSourceEntry,
            Option<crate::sessions::claudecode::ClaudeCheckpoint>,
            Vec<crate::sessions::ClaudeEntryUuid>,
        )> = bincode::options().deserialize(&envelope.payload).unwrap();
        let legacy: Vec<_> = entries
            .iter()
            .map(|(entry, checkpoint, _)| (entry, checkpoint))
            .collect();
        envelope.format_version = LEGACY_CLAUDE_CACHE_FORMAT_VERSION_V13;
        envelope.payload = bincode::options().serialize(&legacy).unwrap();
        fs::write(&shard, bincode::options().serialize(&envelope).unwrap()).unwrap();
    }

    fn claude_shard_format(source: &Path) -> u32 {
        let shard = cache_shard_path(CacheIdentity::for_client(ClientId::Claude), source);
        bincode::options()
            .deserialize::<CachedShardEnvelope>(&fs::read(shard).unwrap())
            .unwrap()
            .format_version
    }

    /// A Claude cache written before rows kept their transcript entry uuid
    /// must keep loading as it is (it can hold history the transcript lost),
    /// and BB rows must still be matched per turn wherever the transcript
    /// still has the entry.
    #[test]
    #[serial_test::serial]
    fn test_legacy_claude_cache_without_entry_uuids_matches_bb_turns() {
        let cache_home = TempDir::new().unwrap();
        let source_home = TempDir::new().unwrap();
        let _cache_env = sandbox_cache_env(cache_home.path());
        let home = source_home.path();
        let session = "33333333-2222-4333-8444-555555555555";
        let source = home.join(format!(".claude/projects/-work-legacy/{session}.jsonl"));
        fs::create_dir_all(source.parent().unwrap()).unwrap();
        let line = |uuid: &str, id: &str, input: i64, output: i64, minute: u32| {
            format!(
                concat!(
                    r#"{{"type":"user","uuid":"{uuid}-user","sessionId":"{session}","timestamp":"2026-09-21T10:{minute:02}:00.000Z","message":{{"role":"user","content":"hi"}}}}"#,
                    "\n",
                    r#"{{"type":"assistant","uuid":"{uuid}","sessionId":"{session}","timestamp":"2026-09-21T10:{minute:02}:05.000Z","requestId":"req_{id}","message":{{"id":"msg_{id}","role":"assistant","model":"claude-sonnet-4-5","content":[{{"type":"text","text":"ok"}}],"usage":{{"input_tokens":{input},"output_tokens":{output}}}}}}}"#,
                    "\n"
                ),
                uuid = uuid,
                session = session,
                minute = minute,
                id = id,
                input = input,
                output = output,
            )
        };
        let old_uuid = "44444444-0000-4000-8000-000000000000";
        let new_uuid = "44444444-0000-4000-8000-000000000001";
        let old_turn = line(old_uuid, "old", 400, 100, 0);
        let new_turn = line(new_uuid, "new", 800, 200, 1);
        fs::write(&source, format!("{old_turn}{new_turn}")).unwrap();

        let bb_dir = home.join(".bb");
        fs::create_dir_all(&bb_dir).unwrap();
        let conn = rusqlite::Connection::open(bb_dir.join("bb.db")).unwrap();
        conn.execute_batch(&format!(
            r#"
            CREATE TABLE threads (id TEXT PRIMARY KEY NOT NULL, project_id TEXT, provider_id TEXT NOT NULL,
                model_override TEXT, title TEXT, parent_thread_id TEXT, created_at INTEGER NOT NULL);
            CREATE TABLE events (id TEXT PRIMARY KEY NOT NULL, thread_id TEXT NOT NULL, turn_id TEXT,
                provider_thread_id TEXT, sequence INTEGER NOT NULL, type TEXT NOT NULL,
                data TEXT NOT NULL, created_at INTEGER NOT NULL);
            CREATE TABLE projects (id TEXT PRIMARY KEY NOT NULL, name TEXT NOT NULL);
            INSERT INTO threads VALUES ('thr_c', NULL, 'claude-code', 'claude-sonnet-4-5', NULL, NULL, 1000);
            INSERT INTO threads VALUES ('thr_pi', NULL, 'pi', 'claude-sonnet-4-5', NULL, NULL, 1000);
            INSERT INTO events VALUES ('u0', 'thr_c', 't0', '{session}', 1, 'thread/tokenUsage/updated',
                '{{"tokenUsage":{{"last":{{"totalTokens":500,"inputTokens":400,"outputTokens":100}}}}}}', 1790762400000);
            INSERT INTO events VALUES ('c0', 'thr_c', 't0', '{session}', 2, 'turn/completed',
                '{{"status":"completed","providerCheckpointId":"{old_uuid}"}}', 1790762400001);
            INSERT INTO events VALUES ('u1', 'thr_c', 't1', '{session}', 3, 'thread/tokenUsage/updated',
                '{{"tokenUsage":{{"last":{{"totalTokens":1000,"inputTokens":800,"outputTokens":200}}}}}}', 1790762460000);
            INSERT INTO events VALUES ('c1', 'thr_c', 't1', '{session}', 4, 'turn/completed',
                '{{"status":"completed","providerCheckpointId":"{new_uuid}"}}', 1790762460001);
            INSERT INTO events VALUES ('u2', 'thr_c', 't2', '{session}', 5, 'thread/tokenUsage/updated',
                '{{"tokenUsage":{{"last":{{"totalTokens":700,"inputTokens":600,"outputTokens":100}}}}}}', 1790762520000);
            INSERT INTO events VALUES ('c2', 'thr_c', 't2', '{session}', 6, 'turn/completed',
                '{{"status":"completed","providerCheckpointId":"44444444-0000-4000-8000-0000000000b2"}}', 1790762520001);
            INSERT INTO events VALUES ('u3', 'thr_pi', 't3', 'pi-session', 1, 'thread/tokenUsage/updated',
                '{{"tokenUsage":{{"last":{{"totalTokens":333,"inputTokens":233,"outputTokens":100}}}}}}', 1790762520000);
            "#
        ))
        .unwrap();
        drop(conn);

        let totals = || {
            let mut totals = std::collections::BTreeMap::<String, (i64, i32)>::new();
            for message in crate::parse_all_messages_with_pricing_with_env_strategy(
                home.to_str().unwrap(),
                &[],
                None,
                false,
                &crate::scanner::ScannerSettings::default(),
            ) {
                let entry = totals.entry(message.client.to_string()).or_default();
                entry.0 += message.tokens.total();
                entry.1 += message.message_count;
            }
            totals.into_iter().collect::<Vec<_>>()
        };
        let both_matched = vec![
            ("bb".to_string(), (1_033, 2)),
            ("claude".to_string(), (1_500, 2)),
        ];
        assert_eq!(totals(), both_matched, "cold");

        // A cache from before entry uuids, for an unchanged transcript: it
        // loads as current and is not rewritten, and the rows are matched by
        // reading the uuids back from the transcript.
        downgrade_claude_shard_to_v13(&source);
        for phase in ["legacy", "legacy warm"] {
            assert_eq!(totals(), both_matched, "{phase}");
            assert_eq!(
                claude_shard_format(&source),
                LEGACY_CLAUDE_CACHE_FORMAT_VERSION_V13,
                "{phase}: an unchanged legacy entry must not be rebuilt"
            );
        }

        // Claude Code then compacts the transcript, dropping the old turn.
        // The cache still holds that row without its uuid, so it cannot be
        // matched to BB's turn: the documented fallback takes every
        // unmatched BB turn of this session as counted. The old row survives
        // (500 still under claude), and the BB-only 700 is the cost.
        fs::write(&source, &new_turn).unwrap();
        for phase in ["compacted", "compacted warm"] {
            assert_eq!(
                totals(),
                vec![
                    ("bb".to_string(), (333, 1)),
                    ("claude".to_string(), (1_500, 2)),
                ],
                "{phase}"
            );
        }
        assert_eq!(claude_shard_format(&source), CLAUDE_CACHE_FORMAT_VERSION);
    }

    #[test]
    fn test_cursor_parser_version_retains_rows_needed_for_recount_proofs() {
        assert_eq!(parser_version(ClientId::Cursor), 6);
    }

    #[test]
    fn test_junie_parser_version_invalidates_rows_without_cost_provenance() {
        assert_eq!(parser_version(ClientId::Junie), 3);
    }

    #[test]
    fn test_parser_version_covers_every_client() {
        // Exhaustiveness itself is compile-enforced by the explicit arms in
        // `parser_version()`; this pins the second half of the contract,
        // that every arm's version is a usable one.
        for client in ClientId::ALL {
            assert!(
                parser_version(client) >= 1,
                "{client:?} needs an explicit parser_version >= 1"
            );
        }
    }

    /// The roster is the single source of truth for shared-parser
    /// versioning: `parser_version()` reads every member's version from its
    /// family's base through `shared_family_version`, so the facts that
    /// cannot be derived from the code itself are the membership and the
    /// offsets. This pins them exactly. Removing a member, dropping a
    /// family, or re-versioning a member with a bare literal in
    /// `parser_version()` fails here; removing a roster entry without
    /// reclassifying the client panics in `parser_version()` itself.
    #[test]
    fn test_shared_parser_family_roster_pins_exact_membership() {
        let expected: &[(&str, &[(ClientId, u32)])] = &[
            (
                "antigravity generation database",
                &[
                    (ClientId::AntigravityCli, 1),
                    (ClientId::AntigravityExtension, 0),
                ],
            ),
            (
                "pi-format",
                &[
                    (ClientId::Pi, 7),
                    (ClientId::Kimchi, 2),
                    (ClientId::Omp, 4),
                    (ClientId::Senpi, 5),
                    (ClientId::Proma, 0),
                    (ClientId::PrimeAgent, 4),
                ],
            ),
            (
                "roo/kilo task log",
                &[
                    (ClientId::RooCode, 0),
                    (ClientId::KiloCode, 0),
                    (ClientId::Cline, 4),
                ],
            ),
            (
                "opencode schema",
                &[
                    (ClientId::OpenCode, 3),
                    (ClientId::MiMoCode, 5),
                    (ClientId::MiMoDesktop, 5),
                    (ClientId::Kilo, 1),
                ],
            ),
            (
                "tencent buddy",
                &[(ClientId::CodeBuddy, 0), (ClientId::WorkBuddy, 2)],
            ),
            (
                "codebuff chat",
                &[(ClientId::Codebuff, 0), (ClientId::Freebuff, 0)],
            ),
        ];
        let expected: Vec<(&str, Vec<(ClientId, u32)>)> = expected
            .iter()
            .map(|(name, members)| (*name, members.to_vec()))
            .collect();
        let actual: Vec<(&str, Vec<(ClientId, u32)>)> = SHARED_PARSER_FAMILIES
            .iter()
            .map(|family| (family.name, family.members.to_vec()))
            .collect();
        assert_eq!(
            actual, expected,
            "SHARED_PARSER_FAMILIES membership or offsets drifted from the pinned roster"
        );
    }

    #[test]
    fn test_shared_parser_family_roster_is_accurate() {
        for family in SHARED_PARSER_FAMILIES {
            // A one-client "family" is an independent parser and belongs
            // outside this table.
            assert!(
                family.members.len() >= 2,
                "the {} family needs at least two members",
                family.name
            );
            for (index, (client, _)) in family.members.iter().enumerate() {
                assert!(
                    ClientId::ALL.contains(client),
                    "{client:?} is declared in the {} family but missing from ClientId::ALL",
                    family.name
                );
                assert!(
                    !family.members[..index]
                        .iter()
                        .any(|(earlier, _)| earlier == client),
                    "{client:?} is listed twice inside the {} family",
                    family.name
                );
            }
        }

        // A client may appear in only one family: a single parser_version
        // cannot track two shared bases at once.
        let mut seen: Vec<ClientId> = Vec::new();
        for family in SHARED_PARSER_FAMILIES {
            for (client, _) in family.members {
                assert!(
                    !seen.contains(client),
                    "{client:?} appears in two shared-parser families"
                );
                seen.push(*client);
            }
        }
    }

    /// The bisection behind roster completeness: every client is either in
    /// exactly one shared family -- versioned from that family's base by
    /// construction -- or independent, with an explicit arm in
    /// `parser_version()`. A client can never go unclassified, because the
    /// exhaustive match fails compilation until a new `ClientId` is either
    /// rostered or given its own arm. A client wired to a shared driver
    /// but given a bare literal anyway lands on the independent side here,
    /// where the edit stays reviewable; cache identities are namespaced by
    /// client (`CacheIdentity`), so an independent integer coinciding with
    /// a family's version is harmless and deliberately not flagged.
    #[test]
    fn test_every_client_is_rostered_once_or_versioned_independently() {
        let mut rostered = 0usize;
        let mut independent = 0usize;
        for client in ClientId::ALL {
            let families: Vec<&str> = SHARED_PARSER_FAMILIES
                .iter()
                .filter(|family| family.members.iter().any(|(member, _)| *member == client))
                .map(|family| family.name)
                .collect();
            match families.as_slice() {
                [] => independent += 1,
                [_] => rostered += 1,
                _ => panic!("{client:?} appears in multiple shared-parser families ({families:?})"),
            }
        }
        assert_eq!(
            rostered,
            SHARED_PARSER_FAMILIES
                .iter()
                .map(|family| family.members.len())
                .sum::<usize>(),
            "every rostered client must classify exactly once"
        );
        assert!(
            independent > 0,
            "sanity: most clients own an independent parser"
        );
    }

    #[test]
    fn test_jcode_fingerprint_tracks_journal_sidecar_changes() {
        let dir = TempDir::new().unwrap();
        let session_path = dir.path().join("session_fixture.json");
        std::fs::write(&session_path, br#"{"messages":[]}"#).unwrap();

        let base = SourceFingerprint::from_jcode_path(&session_path).unwrap();

        let journal_path = dir.path().join("session_fixture.journal.jsonl");
        std::fs::write(
            &journal_path,
            br#"{"append_messages":[]}
"#,
        )
        .unwrap();
        let with_journal = SourceFingerprint::from_jcode_path(&session_path).unwrap();
        assert_ne!(base, with_journal);

        std::fs::write(
            &journal_path,
            br#"{"append_messages":[{"id":"assistant_1"}]}
"#,
        )
        .unwrap();
        let updated_journal = SourceFingerprint::from_jcode_path(&session_path).unwrap();
        assert_ne!(with_journal, updated_journal);
    }

    #[test]
    fn test_grok_fingerprint_tracks_signals_sidecar_changes() {
        let dir = TempDir::new().unwrap();
        let updates_path = dir.path().join("updates.jsonl");
        std::fs::write(&updates_path, b"update\n").unwrap();

        let base = SourceFingerprint::from_grok_path(&updates_path).unwrap();

        let signals_path = dir.path().join("signals.json");
        std::fs::write(&signals_path, br#"{"input":1}"#).unwrap();
        let with_signals = SourceFingerprint::from_grok_path(&updates_path).unwrap();
        assert_ne!(base, with_signals);

        std::fs::write(&signals_path, br#"{"input":2}"#).unwrap();
        let updated_signals = SourceFingerprint::from_grok_path(&updates_path).unwrap();
        assert_ne!(with_signals, updated_signals);
    }

    #[test]
    fn test_grok_fingerprint_tracks_summary_and_events_sidecar_changes() {
        let dir = TempDir::new().unwrap();
        let updates_path = dir.path().join("updates.jsonl");
        std::fs::write(&updates_path, b"update\n").unwrap();

        let base = SourceFingerprint::from_grok_path(&updates_path).unwrap();

        let summary_path = dir.path().join("summary.json");
        std::fs::write(&summary_path, br#"{"model":"grok-3"}"#).unwrap();
        let with_summary = SourceFingerprint::from_grok_path(&updates_path).unwrap();
        assert_ne!(base, with_summary);

        std::fs::write(&summary_path, br#"{"model":"grok-4"}"#).unwrap();
        let updated_summary = SourceFingerprint::from_grok_path(&updates_path).unwrap();
        assert_ne!(with_summary, updated_summary);

        let events_path = dir.path().join("events.jsonl");
        std::fs::write(&events_path, b"event-1\n").unwrap();
        let with_events = SourceFingerprint::from_grok_path(&updates_path).unwrap();
        assert_ne!(updated_summary, with_events);

        std::fs::write(&events_path, b"event-2\n").unwrap();
        let updated_events = SourceFingerprint::from_grok_path(&updates_path).unwrap();
        assert_ne!(with_events, updated_events);
    }

    #[test]
    fn test_reasonix_stats_fingerprint_tracks_appends() {
        let dir = TempDir::new().unwrap();
        let session_path = dir.path().join("2026-08-04.jsonl");
        std::fs::write(&session_path, b"{\"total\":1}\n").unwrap();

        let initial = match SourceFingerprint::check_reasonix_path_samples_only(&session_path, None)
        {
            Some(FingerprintStatus::Changed(fingerprint)) => fingerprint,
            _ => panic!("uncached Reasonix session must produce a fingerprint"),
        };
        assert!(matches!(
            SourceFingerprint::check_reasonix_path_samples_only(&session_path, Some(&initial)),
            Some(FingerprintStatus::Unchanged)
        ));

        std::fs::write(&session_path, b"{\"total\":1}\n{\"total\":2}\n").unwrap();
        match SourceFingerprint::check_reasonix_path_samples_only(&session_path, Some(&initial)) {
            Some(FingerprintStatus::Changed(fingerprint)) => fingerprint,
            _ => panic!("Reasonix stats append must invalidate"),
        };
    }

    #[test]
    fn test_grok_unified_fingerprint_tracks_session_metadata_tree_changes() {
        let dir = TempDir::new().unwrap();
        let logs_dir = dir.path().join(".grok/logs");
        let session_dir = dir.path().join(".grok/sessions/%2Ftmp%2Fproject/session-1");
        std::fs::create_dir_all(&logs_dir).unwrap();
        std::fs::create_dir_all(&session_dir).unwrap();
        let unified_path = logs_dir.join("unified.jsonl");
        std::fs::write(
            &unified_path,
            br#"{"sid":"session-1","msg":"shell.turn.inference_done","ctx":{"prompt_tokens":1,"completion_tokens":1}}"#,
        )
        .unwrap();
        let summary_path = session_dir.join("summary.json");
        std::fs::write(&summary_path, br#"{"current_model_id":"grok-4.5"}"#).unwrap();

        let base = SourceFingerprint::from_grok_path(&unified_path).unwrap();

        std::fs::write(&summary_path, br#"{"current_model_id":"grok-4.6"}"#).unwrap();
        let changed_summary = SourceFingerprint::from_grok_path(&unified_path).unwrap();
        assert_ne!(base, changed_summary);
        assert!(matches!(
            SourceFingerprint::check_grok_path_samples_only(&unified_path, Some(&base)),
            Some(FingerprintStatus::Changed(_))
        ));

        let second_session_dir = dir.path().join(".grok/sessions/%2Ftmp%2Fproject/session-2");
        std::fs::create_dir_all(&second_session_dir).unwrap();
        std::fs::write(
            second_session_dir.join("summary.json"),
            br#"{"current_model_id":"grok-4.7"}"#,
        )
        .unwrap();
        let changed_tree = SourceFingerprint::from_grok_path(&unified_path).unwrap();
        assert_ne!(changed_summary, changed_tree);

        let agent_host_dir = dir.path().join(".grok/agent-host/sessions/session-3");
        std::fs::create_dir_all(&agent_host_dir).unwrap();
        std::fs::write(
            agent_host_dir.join("meta.json"),
            br#"{"workspacePaths":["/tmp/agent-host"]}"#,
        )
        .unwrap();
        let Some(FingerprintStatus::Changed(changed_agent_host)) =
            SourceFingerprint::check_grok_path_samples_only(&unified_path, Some(&changed_tree))
        else {
            panic!("agent-host meta.json creation must invalidate unified.jsonl");
        };

        // Atomic writes to usage.json inside agent-host/sessions/<id>/ must NOT
        // spuriously invalidate unified.jsonl (which only reads meta.json & grok-session-model).
        let tmp_usage = agent_host_dir.join("usage.json.tmp");
        std::fs::write(
            &tmp_usage,
            br#"{"sessionId":"session-3","session":{"inputTokens":10,"outputTokens":2,"totalTokens":12},"turns":[]}"#,
        )
        .unwrap();
        std::fs::rename(&tmp_usage, agent_host_dir.join("usage.json")).unwrap();
        assert!(matches!(
            SourceFingerprint::check_grok_path_samples_only(
                &unified_path,
                Some(&changed_agent_host),
            ),
            Some(FingerprintStatus::Unchanged)
        ));

        // Writing grok-session-model must invalidate unified.jsonl, even when legacy
        // `.grok/sessions` does not exist.
        let no_legacy_dir = TempDir::new().unwrap();
        let no_legacy_logs = no_legacy_dir.path().join(".grok/logs");
        let no_legacy_ah = no_legacy_dir
            .path()
            .join(".grok/agent-host/sessions/only-ah");
        std::fs::create_dir_all(&no_legacy_logs).unwrap();
        std::fs::create_dir_all(&no_legacy_ah).unwrap();
        let no_legacy_unified = no_legacy_logs.join("unified.jsonl");
        std::fs::write(&no_legacy_unified, b"{}\n").unwrap();
        let base_no_legacy = SourceFingerprint::from_grok_path(&no_legacy_unified).unwrap();
        std::fs::write(no_legacy_ah.join("grok-session-model"), b"grok-4.7\n").unwrap();
        assert!(matches!(
            SourceFingerprint::check_grok_path_samples_only(
                &no_legacy_unified,
                Some(&base_no_legacy),
            ),
            Some(FingerprintStatus::Changed(_))
        ));
    }

    #[test]
    fn test_grok_agent_host_usage_fingerprint_tracks_meta_and_model_sidecars() {
        let dir = TempDir::new().unwrap();
        let session_dir = dir.path().join(".grok/agent-host/sessions/session-1");
        std::fs::create_dir_all(&session_dir).unwrap();
        let usage_path = session_dir.join("usage.json");
        std::fs::write(
            &usage_path,
            br#"{"sessionId":"session-1","session":{"inputTokens":10,"outputTokens":2,"totalTokens":12},"turns":[]}"#,
        )
        .unwrap();

        let base = SourceFingerprint::from_grok_path(&usage_path).unwrap();
        assert!(matches!(
            SourceFingerprint::check_grok_path_samples_only(&usage_path, Some(&base)),
            Some(FingerprintStatus::Unchanged)
        ));

        let meta_path = session_dir.join("meta.json");
        std::fs::write(&meta_path, br#"{"workspacePaths":["/tmp/project-a"]}"#).unwrap();
        let Some(FingerprintStatus::Changed(with_meta)) =
            SourceFingerprint::check_grok_path_samples_only(&usage_path, Some(&base))
        else {
            panic!("meta.json creation must invalidate usage.json cache entry");
        };

        let model_path = session_dir.join("grok-session-model");
        std::fs::write(&model_path, b"grok-4.7\n").unwrap();
        let Some(FingerprintStatus::Changed(with_model)) =
            SourceFingerprint::check_grok_path_samples_only(&usage_path, Some(&with_meta))
        else {
            panic!("grok-session-model creation must invalidate usage.json cache entry");
        };

        std::fs::remove_file(&model_path).unwrap();
        assert!(matches!(
            SourceFingerprint::check_grok_path_samples_only(&usage_path, Some(&with_model)),
            Some(FingerprintStatus::Changed(_))
        ));
    }

    #[test]
    fn test_grok_usage_fingerprint_tracks_sibling_updates_jsonl() {
        let dir = TempDir::new().unwrap();
        let session_dir = dir.path().join("standalone-session");
        std::fs::create_dir_all(&session_dir).unwrap();
        let usage_path = session_dir.join("usage.json");
        std::fs::write(
            &usage_path,
            br#"{"sessionId":"session-1","session":{"inputTokens":10,"outputTokens":2,"totalTokens":12},"turns":[]}"#,
        )
        .unwrap();

        let base = SourceFingerprint::from_grok_path(&usage_path).unwrap();
        assert!(matches!(
            SourceFingerprint::check_grok_path_samples_only(&usage_path, Some(&base)),
            Some(FingerprintStatus::Unchanged)
        ));

        let updates_path = session_dir.join("updates.jsonl");
        std::fs::write(&updates_path, b"{}\n").unwrap();
        let Some(FingerprintStatus::Changed(with_updates)) =
            SourceFingerprint::check_grok_path_samples_only(&usage_path, Some(&base))
        else {
            panic!("creating sibling updates.jsonl must invalidate usage.json cache entry");
        };
        assert!(matches!(
            SourceFingerprint::check_grok_path_samples_only(&usage_path, Some(&with_updates)),
            Some(FingerprintStatus::Unchanged)
        ));

        std::fs::remove_file(&updates_path).unwrap();
        assert!(matches!(
            SourceFingerprint::check_grok_path_samples_only(&usage_path, Some(&with_updates)),
            Some(FingerprintStatus::Changed(_))
        ));
    }

    #[test]
    fn test_kiro_ide_fingerprint_tracks_messages_sidecar_changes() {
        let dir = TempDir::new().unwrap();
        let sess_dir = dir.path().join("workspace-a/sess_02f1c107");
        std::fs::create_dir_all(&sess_dir).unwrap();
        let session_path = sess_dir.join("session.json");
        std::fs::write(&session_path, br#"{"schemaVersion":"1.0.0"}"#).unwrap();

        let base = SourceFingerprint::from_kiro_path(&session_path).unwrap();

        // messages.jsonl appearing (session.json untouched) must invalidate.
        let messages_path = sess_dir.join("messages.jsonl");
        std::fs::write(
            &messages_path,
            br#"{"role":"user","content":"hello"}
"#,
        )
        .unwrap();
        let with_messages = SourceFingerprint::from_kiro_path(&session_path).unwrap();
        assert_ne!(base, with_messages);

        // An append landing after the last session.json write must invalidate.
        std::fs::write(
            &messages_path,
            br#"{"role":"user","content":"hello"}
{"role":"assistant","content":"world"}
"#,
        )
        .unwrap();
        let updated_messages = SourceFingerprint::from_kiro_path(&session_path).unwrap();
        assert_ne!(with_messages, updated_messages);

        // A CLI source records its absent same-stem JSONL sidecar so a later
        // creation invalidates the cache without reparsing the primary file.
        let cli_path = dir.path().join("cli-session.json");
        std::fs::write(&cli_path, b"{}").unwrap();
        let cli_fingerprint = SourceFingerprint::from_kiro_path(&cli_path).unwrap();
        assert!(cli_fingerprint.related_files.iter().any(|related| {
            related.suffix == "messages.jsonl"
                && related.path.to_path_buf() == dir.path().join("cli-session.jsonl")
                && !related.exists
        }));
    }

    #[test]
    fn test_kiro_cli_fingerprint_tracks_same_stem_jsonl_changes() {
        let dir = TempDir::new().unwrap();
        let session_path = dir.path().join("cli-session.json");
        std::fs::write(&session_path, br#"{"sessionId":"session-1"}"#).unwrap();

        let base = SourceFingerprint::from_kiro_path(&session_path).unwrap();

        let messages_path = dir.path().join("cli-session.jsonl");
        std::fs::write(&messages_path, b"message-1\n").unwrap();
        let with_messages = SourceFingerprint::from_kiro_path(&session_path).unwrap();
        assert_ne!(base, with_messages);

        std::fs::write(&messages_path, b"message-2\n").unwrap();
        let updated_messages = SourceFingerprint::from_kiro_path(&session_path).unwrap();
        assert_ne!(with_messages, updated_messages);
    }

    #[test]
    fn test_vibe_fingerprint_tracks_journal_segment_changes() {
        let dir = TempDir::new().unwrap();
        let session_dir = dir.path().join("unified/sess-fingerprint");
        std::fs::create_dir_all(session_dir.join("journal")).unwrap();
        let meta_path = session_dir.join("meta.json");
        std::fs::write(&meta_path, br#"{"session_id":"sess-fingerprint"}"#).unwrap();

        let journal_path = session_dir.join("journal/0000000000000001.jsonl");
        std::fs::write(&journal_path, b"event-one\n").unwrap();
        let base = SourceFingerprint::from_vibe_path(&meta_path).unwrap();
        assert_eq!(base.related_files.len(), 1);

        // An append landing after the last meta.json write must invalidate.
        std::fs::write(&journal_path, b"event-one\nevent-two\n").unwrap();
        let appended = SourceFingerprint::from_vibe_path(&meta_path).unwrap();
        assert_ne!(base, appended);

        // A new segment appearing (rotation starts a fresh file) must
        // invalidate even when the old segment is untouched.
        std::fs::write(
            session_dir.join("journal/0000000000000002.jsonl"),
            b"event-three\n",
        )
        .unwrap();
        let rotated_in = SourceFingerprint::from_vibe_path(&meta_path).unwrap();
        assert_ne!(appended, rotated_in);

        // The old segment falling out of the retained set must invalidate too.
        std::fs::remove_file(&journal_path).unwrap();
        let rotated_out = SourceFingerprint::from_vibe_path(&meta_path).unwrap();
        assert_ne!(rotated_in, rotated_out);
    }

    #[test]
    fn test_vibe_fingerprint_tracks_current_generation_projection_state() {
        let dir = TempDir::new().unwrap();
        let session_dir = dir.path().join("unified/sess-generation");
        std::fs::create_dir_all(session_dir.join("journal")).unwrap();
        let meta_path = session_dir.join("meta.json");
        std::fs::write(&meta_path, br#"{"session_id":"sess-generation"}"#).unwrap();
        let current_path = session_dir.join("CURRENT");
        std::fs::write(&current_path, br#"{"generation":"0000000000000001"}"#).unwrap();
        let first = session_dir.join("generations/0000000000000001");
        std::fs::create_dir_all(&first).unwrap();
        std::fs::write(first.join("projection-state.json"), b"usage-one\n").unwrap();
        let base = SourceFingerprint::from_vibe_path(&meta_path).unwrap();

        // A fold publishes a new generation and repoints `CURRENT` at it.
        let second = session_dir.join("generations/0000000000000002");
        std::fs::create_dir_all(&second).unwrap();
        std::fs::write(second.join("projection-state.json"), b"usage-two\n").unwrap();
        std::fs::write(&current_path, br#"{"generation":"0000000000000002"}"#).unwrap();
        let refolded = SourceFingerprint::from_vibe_path(&meta_path).unwrap();
        assert_ne!(base, refolded);

        // The projection state `CURRENT` names must participate as well.
        std::fs::write(second.join("projection-state.json"), b"usage-three\n").unwrap();
        let rewritten = SourceFingerprint::from_vibe_path(&meta_path).unwrap();
        assert_ne!(refolded, rewritten);
    }

    #[test]
    #[serial_test::serial]
    fn test_vibe_parser_version_bump_reparses_stale_cached_rows() {
        let temp_home = TempDir::new().unwrap();
        let _env = sandbox_cache_env(temp_home.path());

        // A unified-layout session whose journal carries billable usage.
        let session_dir = temp_home.path().join("unified/sess-v2-migration");
        std::fs::create_dir_all(session_dir.join("journal")).unwrap();
        let meta_path = session_dir.join("meta.json");
        std::fs::write(
            &meta_path,
            br#"{"session_id":"sess-v2-migration","config":{"active_model":"zai-glm-5-3"}}"#,
        )
        .unwrap();
        std::fs::write(
            session_dir.join("journal/0000000000000001.jsonl"),
            b"{\"type\":\"action_result\",\"payload\":{\"result\":{\"type\":\"completion_succeeded\",\"result\":{\"usage\":{\"input_tokens\":15000,\"output_tokens\":900,\"cached_input_tokens\":12000,\"total_tokens\":15900}}}}}\n",
        )
        .unwrap();

        // Seed the cache the way a v1-era scan left it: an entry under the
        // pre-bump identity holding the stale row shape (family-inferred
        // provider, no billing identity, zero usage from a stats-less parse).
        let stale_row = crate::sessions::UnifiedMessage::new_with_dedup(
            "vibe",
            "zai-glm-5-3",
            "zai",
            "sess-v2-migration",
            0,
            crate::TokenBreakdown::default(),
            0.0,
            Some("vibe:sess-v2-migration".to_string()),
        );
        let mut cache = SourceMessageCache::load();
        cache.insert(CachedSourceEntry::new(
            CacheIdentity::for_client_at_version(ClientId::Vibe, 1),
            &meta_path,
            SourceFingerprint::from_vibe_path(&meta_path).unwrap(),
            vec![stale_row],
            Vec::new(),
            None,
        ));
        cache.save_if_dirty();
        drop(cache);

        // The running v2 identity must not serve the v1 entry: the lane
        // re-parses instead of replaying the stale row.
        assert!(
            SourceMessageCache::load()
                .get(CacheIdentity::for_client(ClientId::Vibe), &meta_path)
                .is_none(),
            "a v1-cached vibe entry must be invalidated by the v2 parser version"
        );

        // The re-parse produces the journal usage and the Mistral billing
        // attribution the bump exists to deliver.
        let messages = crate::sessions::vibe::parse_vibe_file(&meta_path);
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].tokens.input, 3000); // 15000 - 12000
        assert_eq!(messages[0].tokens.output, 900);
        assert_eq!(messages[0].tokens.cache_read, 12000);
        assert_eq!(messages[0].provider_id, "mistralai");
        assert_eq!(messages[0].billing_identity.id(), Some("mistral"));
    }

    #[test]
    fn test_droid_fingerprint_tracks_fallback_jsonl_changes() {
        let dir = TempDir::new().unwrap();
        let settings_path = dir.path().join("session.settings.json");
        std::fs::write(&settings_path, br#"{"tokenUsage":{"inputTokens":1}}"#).unwrap();

        let base = SourceFingerprint::from_droid_path(&settings_path).unwrap();

        let jsonl_path = dir.path().join("session.jsonl");
        std::fs::write(&jsonl_path, b"Model: Claude Sonnet 4\n").unwrap();
        let with_jsonl = SourceFingerprint::from_droid_path(&settings_path).unwrap();
        assert_ne!(base, with_jsonl);

        std::fs::write(&jsonl_path, b"Model: Claude Opus 4\n").unwrap();
        let updated_jsonl = SourceFingerprint::from_droid_path(&settings_path).unwrap();
        assert_ne!(with_jsonl, updated_jsonl);
    }

    #[test]
    fn test_kimi_fingerprint_tracks_legacy_config_but_keeps_kimi_code_self_contained() {
        let dir = TempDir::new().unwrap();
        let legacy_path = dir.path().join(".kimi/sessions/group/session/wire.jsonl");
        std::fs::create_dir_all(legacy_path.parent().unwrap()).unwrap();
        std::fs::write(&legacy_path, b"usage\n").unwrap();

        let legacy_base = SourceFingerprint::from_kimi_path(&legacy_path).unwrap();
        let legacy_config = dir.path().join(".kimi/config.json");
        std::fs::write(&legacy_config, br#"{"model":"kimi-k2"}"#).unwrap();
        let legacy_with_config = SourceFingerprint::from_kimi_path(&legacy_path).unwrap();
        assert_ne!(legacy_base, legacy_with_config);

        std::fs::write(&legacy_config, br#"{"model":"kimi-k3"}"#).unwrap();
        let legacy_updated_config = SourceFingerprint::from_kimi_path(&legacy_path).unwrap();
        assert_ne!(legacy_with_config, legacy_updated_config);

        let code_path = dir
            .path()
            .join(".kimi-code/sessions/workspace/session/agents/main/wire.jsonl");
        std::fs::create_dir_all(code_path.parent().unwrap()).unwrap();
        std::fs::write(&code_path, b"usage.record\n").unwrap();
        let code_base = SourceFingerprint::from_kimi_path(&code_path).unwrap();
        assert_eq!(code_base, SourceFingerprint::from_path(&code_path).unwrap());

        let would_be_config = crate::sessions::kimi::kimi_config_path(&code_path).unwrap();
        std::fs::create_dir_all(would_be_config.parent().unwrap()).unwrap();
        std::fs::write(&would_be_config, br#"{"model":"unrelated"}"#).unwrap();
        let code_with_config = SourceFingerprint::from_kimi_path(&code_path).unwrap();
        assert_eq!(code_base, code_with_config);
    }

    #[test]
    fn test_fx_fingerprint_tracks_session_sidecar_and_ignores_the_shared_index() {
        let dir = TempDir::new().unwrap();
        let sessions_dir = dir.path().join("sessions");
        let session_dir = sessions_dir.join("sess-1");
        std::fs::create_dir_all(&session_dir).unwrap();
        let usage_path = session_dir.join("usage-v2.json");
        std::fs::write(
            &usage_path,
            br#"{"schema_version":1,"session_id":"sess-1","snapshot":{"models":[{"model":"zai/glm-5.2","input_tokens":10,"output_tokens":5}]}}"#,
        )
        .unwrap();

        // A session whose `session.json` has not been written yet records the
        // absence, so its later creation invalidates without the snapshot ever
        // being rewritten.
        let base = SourceFingerprint::from_fx_path(&usage_path).unwrap();
        assert!(base
            .related_files
            .iter()
            .any(|related| related.suffix == "session.json" && !related.exists));

        let meta_path = session_dir.join("session.json");
        std::fs::write(
            &meta_path,
            br#"{"workspace_root":"/repo/one","updated_at_ms":1787196905040}"#,
        )
        .unwrap();
        let with_meta = SourceFingerprint::from_fx_path(&usage_path).unwrap();
        assert_ne!(base, with_meta);
        assert!(matches!(
            SourceFingerprint::check_fx_path_samples_only(&usage_path, Some(&base)),
            Some(FingerprintStatus::Changed(_))
        ));

        // A sidecar-only rewrite carries the workspace root and the
        // authoritative timestamps, so it must miss the cache even though
        // usage-v2.json is untouched.
        std::fs::write(
            &meta_path,
            br#"{"workspace_root":"/repo/two","updated_at_ms":1787456105040}"#,
        )
        .unwrap();
        assert!(matches!(
            SourceFingerprint::check_fx_path_samples_only(&usage_path, Some(&with_meta)),
            Some(FingerprintStatus::Changed(_))
        ));
        let moved = SourceFingerprint::from_fx_path(&usage_path).unwrap();

        // The shared index is deliberately outside the identity: it backs every
        // fx session, so appending one would otherwise evict all the others.
        std::fs::write(
            sessions_dir.join("index.json"),
            br#"{"sessions":[{"id":"sess-1","title":"One"},{"id":"sess-2","title":"Two"}]}"#,
        )
        .unwrap();
        assert!(
            matches!(
                SourceFingerprint::check_fx_path_samples_only(&usage_path, Some(&moved)),
                Some(FingerprintStatus::Unchanged)
            ),
            "a new session in the shared index must not invalidate an existing session's entry"
        );

        // Entries written before the sidecar joined the identity carry no
        // related files at all, and the count mismatch alone retires them on
        // the first scan. That is why widening the identity needs no
        // parser_version bump: nothing byte-identical parses differently, and
        // every pre-existing entry is already rebuilt exactly once. The counter
        // below also includes the cost-provenance and raw-model pricing changes;
        // neither is caused by adding the session sidecar to the fingerprint.
        let legacy = SourceFingerprint {
            related_files: Vec::new(),
            ..moved
        };
        assert!(matches!(
            SourceFingerprint::check_fx_path_samples_only(&usage_path, Some(&legacy)),
            Some(FingerprintStatus::Changed(_))
        ));
        assert_eq!(parser_version(ClientId::Fx), 5);
    }

    #[test]
    fn test_fx_parser_version_invalidates_rows_without_cost_provenance() {
        // A `usage-v2.json` that never carried `total_cost` is byte-identical
        // before and after the parser stopped stamping its absence as a
        // provider-reported $0.00, so the fingerprint keeps matching and only
        // this bump discards the v1 rows still holding the authoritative zero.
        // Generation 3 also rebuilds v2 rows missing the prefixed raw model key,
        // generation 4 reparses native logs that previously failed on `null`
        // token fields, and generation 5 attributes native logs to paired
        // `model_call` models instead of `fx-unknown`.
        assert_eq!(parser_version(ClientId::Fx), 5);
    }

    #[test]
    #[serial_test::serial]
    fn test_fx_sidecar_edit_is_reflected_while_an_index_title_edit_stays_warm() {
        let temp_home = TempDir::new().unwrap();
        let _cache_env = sandbox_cache_env(temp_home.path());
        let source_home = TempDir::new().unwrap();
        let sessions_dir = PathBuf::from(
            ClientId::Fx
                .data()
                .resolve_path_with_env_strategy(&source_home.path().to_string_lossy(), false),
        );
        let session_dir = sessions_dir.join("sess-1");
        std::fs::create_dir_all(&session_dir).unwrap();
        let usage_path = session_dir.join("usage-v2.json");
        std::fs::write(
            &usage_path,
            br#"{"schema_version":1,"session_id":"sess-1","snapshot":{"total_cost":0.01,"request_count":1,"models":[{"model":"zai/glm-5.2","total_cost":0.01,"input_tokens":10,"output_tokens":5,"request_count":1}]}}"#,
        )
        .unwrap();
        let meta_path = session_dir.join("session.json");
        std::fs::write(
            &meta_path,
            br#"{"workspace_root":"/repo/one","updated_at_ms":1787196905040}"#,
        )
        .unwrap();
        let index_path = sessions_dir.join("index.json");
        std::fs::write(
            &index_path,
            br#"{"schema_version":3,"sessions":[{"id":"sess-1","title":"First title"}]}"#,
        )
        .unwrap();

        let scan = |home: &std::path::Path| {
            crate::parse_all_messages_with_pricing_with_env_strategy(
                home.to_str().unwrap(),
                &["fx".to_string()],
                None,
                false,
                &crate::scanner::ScannerSettings::default(),
            )
        };
        let identity = CacheIdentity::for_client(ClientId::Fx);
        let assert_warm = |context: &str| {
            let cache = SourceMessageCache::load();
            let entry = cache
                .get(identity, &usage_path)
                .unwrap_or_else(|| panic!("{context}: the fx entry should have been persisted"));
            assert!(
                matches!(
                    SourceFingerprint::check_fx_path_samples_only(
                        &usage_path,
                        Some(&entry.fingerprint)
                    ),
                    Some(FingerprintStatus::Unchanged)
                ),
                "{context}: the session should still hit the cache warm"
            );
        };

        let first = scan(source_home.path());
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].workspace_key.as_deref(), Some("/repo/one"));
        assert_eq!(first[0].timestamp, 1787196905040);
        assert_eq!(first[0].session_title.as_deref(), Some("First title"));
        assert_warm("an untouched session");

        // Title-only edit in the shared index: reflected on the next scan, and
        // it must cost nothing -- no entry is invalidated.
        std::fs::write(
            &index_path,
            br#"{"schema_version":3,"sessions":[{"id":"sess-1","title":"Renamed in the index"}]}"#,
        )
        .unwrap();
        let second = scan(source_home.path());
        assert_eq!(second.len(), 1);
        assert_eq!(
            second[0].session_title.as_deref(),
            Some("Renamed in the index")
        );
        assert_eq!(second[0].workspace_key.as_deref(), Some("/repo/one"));
        assert_warm("a title-only index edit");

        // Sidecar-only edit: usage-v2.json is untouched, but session.json now
        // names a different workspace and a different day.
        std::fs::write(
            &meta_path,
            br#"{"workspace_root":"/repo/two","updated_at_ms":1787456105040}"#,
        )
        .unwrap();
        let third = scan(source_home.path());
        assert_eq!(third.len(), 1);
        assert_eq!(
            third[0].workspace_key.as_deref(),
            Some("/repo/two"),
            "a session.json rewrite must not be served from the cached parse"
        );
        assert_eq!(third[0].timestamp, 1787456105040);
        assert_ne!(
            third[0].date, first[0].date,
            "the authoritative timestamp lives in the sidecar, so a stale parse misplaces the day"
        );
        assert_eq!(
            third[0].session_title.as_deref(),
            Some("Renamed in the index")
        );
        assert_eq!(third[0].tokens, first[0].tokens);
        assert_warm("a re-parsed session");
    }

    #[test]
    #[serial_test::serial]
    fn test_kiro_cli_credit_cache_is_rebuilt_without_source_changes() {
        let cache_home = TempDir::new().unwrap();
        let _cache_env = sandbox_cache_env(cache_home.path());
        let source_home = TempDir::new().unwrap();
        let source = PathBuf::from(
            ClientId::Kiro
                .data()
                .resolve_path_with_env_strategy(&source_home.path().to_string_lossy(), false),
        )
        .join("credits.json");
        std::fs::create_dir_all(source.parent().unwrap()).unwrap();
        std::fs::write(
            &source,
            r#"{"session_id":"cached-credits","session_state":{"conversation_metadata":{"user_turn_metadatas":[{"input_token_count":1,"output_token_count":2,"metering_usage":[{"value":0.25,"unit":"credit"}]},{"input_token_count":3,"output_token_count":4,"metering_usage":[{"value":0.25,"unit":"credit"}]}]}}}"#,
        )
        .unwrap();
        std::fs::write(source.with_extension("jsonl"), "").unwrap();
        let fingerprint = match SourceFingerprint::check_kiro_path_samples_only(&source, None)
            .unwrap()
        {
            FingerprintStatus::Changed(fingerprint) => fingerprint,
            FingerprintStatus::Unchanged => panic!("an uncached source must build a fingerprint"),
        };
        let identity = CacheIdentity::for_client(ClientId::Kiro);
        let stale_identity = CacheIdentity {
            namespace: identity.namespace,
            parser_version: 2,
        };
        let mut stale_messages = crate::sessions::kiro::parse_kiro_file(&source);
        assert_eq!(stale_messages.len(), 2);
        stale_messages[0].cost = 0.02;
        stale_messages[0].mark_provider_reported_cost();
        stale_messages[1].cost = 0.0;
        stale_messages[1].cost_source = crate::sessions::CostSource::Unknown;
        let stale_entry = CachedSourceEntry::new(
            stale_identity,
            &source,
            fingerprint.clone(),
            stale_messages,
            Vec::new(),
            None,
        );
        let shard = cache_shard_path(identity, &source);
        ensure_cache_dir(shard.parent().unwrap()).unwrap();
        write_shard_with_limit(
            &shard,
            stale_identity,
            &[stale_entry],
            MAX_CACHE_SHARD_BYTES,
        )
        .unwrap();
        assert!(SourceMessageCache::load().get(identity, &source).is_none());
        assert!(matches!(
            SourceFingerprint::check_kiro_path_samples_only(&source, Some(&fingerprint)),
            Some(FingerprintStatus::Unchanged)
        ));

        let parse = || {
            crate::parse_all_messages_with_pricing_with_env_strategy(
                source_home.path().to_str().unwrap(),
                &["kiro".to_string()],
                None,
                false,
                &crate::scanner::ScannerSettings::default(),
            )
        };
        let first = parse();
        assert_eq!(first.len(), 2);
        for message in &first {
            assert!((message.cost - 0.01).abs() < 1e-9);
            assert_eq!(
                message.cost_source,
                crate::sessions::CostSource::ProviderReported
            );
        }
        let rebuilt = SourceMessageCache::load();
        let cached = rebuilt.get(identity, &source).unwrap();
        assert_eq!(cached.fingerprint, fingerprint);
        assert_eq!(cached.messages, first);
        assert_eq!(
            parse(),
            first,
            "warm cache must retain per-turn cost authority"
        );
    }

    #[test]
    #[serial_test::serial]
    fn test_kiro_v6_cache_is_rebuilt_with_per_request_context() {
        let cache_home = TempDir::new().unwrap();
        let _cache_env = sandbox_cache_env(cache_home.path());
        let source_home = TempDir::new().unwrap();
        let dir = PathBuf::from(
            ClientId::Kiro
                .data()
                .resolve_path_with_env_strategy(&source_home.path().to_string_lossy(), false),
        )
        .join("workspace")
        .join("sess_cache_v6");
        std::fs::create_dir_all(&dir).unwrap();
        let source = dir.join("session.json");
        std::fs::write(&source, r#"{"modelId":"claude-sonnet-5-5"}"#).unwrap();
        std::fs::write(
            dir.join("messages.jsonl"),
            r#"{"payload":{"type":"user","content":"12345678"}}
{"payload":{"type":"session_metadata","key":"contextUsage","value":{"usagePercentage":10}}}
{"payload":{"type":"assistant","content":"done"}}
{"payload":{"type":"session_metadata","key":"contextUsage","value":{"usagePercentage":20}}}
{"payload":{"type":"usage_summary","requestIds":["first","second"],"promptTurnSummaries":[{"unit":"credit","usage":1}],"contextBreakdown":{"modelCalls":2,"window":{"sizeTokens":1000000}}}}
{"payload":{"type":"turn_end"}}
"#,
        )
        .unwrap();
        let FingerprintStatus::Changed(fingerprint) =
            SourceFingerprint::check_kiro_path_samples_only(&source, None).unwrap()
        else {
            panic!("an uncached source must build a fingerprint");
        };
        let mut stale_messages = crate::sessions::kiro::parse_kiro_file(&source);
        assert_eq!(stale_messages.len(), 1);
        // Version 6 used just the final 20% sample from the same 1M window.
        stale_messages[0].tokens.cache_read = 200_000 - stale_messages[0].tokens.input;
        let stale_identity = CacheIdentity::for_client_at_version(ClientId::Kiro, 6);
        let identity = CacheIdentity::for_client(ClientId::Kiro);
        let stale_entry = CachedSourceEntry::new(
            stale_identity,
            &source,
            fingerprint.clone(),
            stale_messages,
            Vec::new(),
            None,
        );
        let shard = cache_shard_path(identity, &source);
        ensure_cache_dir(shard.parent().unwrap()).unwrap();
        write_shard_with_limit(
            &shard,
            stale_identity,
            &[stale_entry],
            MAX_CACHE_SHARD_BYTES,
        )
        .unwrap();
        assert!(matches!(
            read_shard(&shard, stale_identity),
            ShardReadStatus::Loaded(entries) if entries.len() == 1
        ));
        assert!(SourceMessageCache::load().get(identity, &source).is_none());

        let messages = crate::parse_all_messages_with_pricing_with_env_strategy(
            source_home.path().to_str().unwrap(),
            &["kiro".to_string()],
            None,
            false,
            &crate::scanner::ScannerSettings::default(),
        );
        assert_eq!(messages.len(), 1);
        let message = &messages[0];
        assert_eq!(message.tokens.input + message.tokens.cache_read, 300_000);
        assert_eq!(message.message_count, 2);
        assert!((message.cost - 0.04).abs() < 1e-9);
        assert!(message.has_authoritative_cost());
        let rebuilt = SourceMessageCache::load().get(identity, &source).unwrap();
        assert_eq!(rebuilt.fingerprint, fingerprint);
        assert_eq!(rebuilt.messages, messages);
    }

    #[test]
    #[serial_test::serial]
    fn test_kimi_stale_parser_cache_is_rejected_and_rebuilt_with_same_fingerprint() {
        let temp_home = TempDir::new().unwrap();
        let _cache_env = sandbox_cache_env(temp_home.path());
        let source_home = TempDir::new().unwrap();
        // Spelled the way the scan will spell it. `ClientDef::resolve_path`
        // joins the root with `/` and `WalkDir` appends the components below it
        // with the platform separator, so on Windows the parse stores this
        // entry under `<home>/.kimi/sessions\group\session\wire.jsonl` while a
        // `Path::join` fixture asks for it back under all backslashes.
        // `CachedPath` keys on the OS string as written, so those are two keys
        // for one file and the lookup below found nothing.
        let wire_path = PathBuf::from(
            ClientId::Kimi
                .data()
                .resolve_path_with_env_strategy(&source_home.path().to_string_lossy(), false),
        )
        .join("group")
        .join("session")
        .join("wire.jsonl");
        std::fs::create_dir_all(wire_path.parent().unwrap()).unwrap();
        std::fs::write(
            &wire_path,
            concat!(
                r#"{"type":"metadata","protocol_version":"1.3"}"#,
                "\n",
                r#"{"timestamp":1770983410.0,"message":{"type":"StatusUpdate","payload":{"token_usage":{"input_other":9223372036854775807,"output":9223372036854775807,"input_cache_read":2,"input_cache_creation":0},"message_id":"msg-extreme"}}}"#,
                "\n",
            ),
        )
        .unwrap();

        let fingerprint = match SourceFingerprint::check_kimi_path_samples_only(&wire_path, None)
            .unwrap()
        {
            FingerprintStatus::Changed(fingerprint) => fingerprint,
            FingerprintStatus::Unchanged => panic!("an uncached source must build a fingerprint"),
        };
        let identity = CacheIdentity::for_client(ClientId::Kimi);
        let stale_identity = CacheIdentity {
            namespace: identity.namespace,
            parser_version: identity.parser_version.saturating_sub(1),
        };
        let stale_message = UnifiedMessage::new(
            "kimi",
            "stale-model",
            "moonshot",
            "stale-session",
            1,
            TokenBreakdown {
                input: 999,
                output: 1,
                cache_read: 0,
                cache_write: 0,
                cache_write_1h: 0,
                reasoning: 0,
            },
            0.0,
        );
        let stale_entry = CachedSourceEntry::new(
            stale_identity,
            &wire_path,
            fingerprint.clone(),
            vec![stale_message],
            Vec::new(),
            None,
        );
        let stale_shard = cache_shard_path(identity, &wire_path);
        ensure_cache_dir(stale_shard.parent().unwrap()).unwrap();
        write_shard_with_limit(
            &stale_shard,
            stale_identity,
            &[stale_entry],
            MAX_CACHE_SHARD_BYTES,
        )
        .unwrap();

        let loaded = SourceMessageCache::load();
        assert!(loaded.get(identity, &wire_path).is_none());
        assert!(matches!(
            SourceFingerprint::check_kimi_path_samples_only(&wire_path, Some(&fingerprint)),
            Some(FingerprintStatus::Unchanged)
        ));

        let first = crate::parse_all_messages_with_pricing_with_env_strategy(
            source_home.path().to_str().unwrap(),
            &["kimi".to_string()],
            None,
            false,
            &crate::scanner::ScannerSettings::default(),
        );
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].tokens.input, i64::MAX);
        assert_eq!(first[0].tokens.output, i64::MAX);
        assert_eq!(first[0].tokens.cache_read, 2);
        assert_eq!(first[0].tokens.cache_write, 0);
        assert!(
            matches!(
                SourceFingerprint::check_kimi_path_samples_only(&wire_path, Some(&fingerprint)),
                Some(FingerprintStatus::Unchanged)
            ),
            "parser-version invalidation must not require a source rewrite"
        );

        let rebuilt = SourceMessageCache::load();
        let cached = rebuilt
            .get(identity, &wire_path)
            .expect("production loader should persist the reparsed Kimi entry");
        assert_eq!(cached.parser_version, identity.parser_version);
        assert_eq!(cached.fingerprint, fingerprint);
        assert_eq!(cached.messages.len(), 1);
        assert_eq!(cached.messages[0].tokens.input, i64::MAX);
        assert_eq!(cached.messages[0].tokens.output, i64::MAX);
        assert_eq!(cached.messages[0].tokens.cache_read, 2);
        assert_eq!(cached.messages[0].tokens.cache_write, 0);

        let second = crate::parse_all_messages_with_pricing_with_env_strategy(
            source_home.path().to_str().unwrap(),
            &["kimi".to_string()],
            None,
            false,
            &crate::scanner::ScannerSettings::default(),
        );
        assert_eq!(second, first);
    }

    /// The shared roo/kilo base bump is what retires cached task-log rows.
    /// Their bytes never change when the parser is fixed, so a warm entry at
    /// the old version would keep serving the double-counted input, the
    /// mislabeled provider and the stale cost authority forever. Removing the
    /// `ROO_KILO_TASK_LOG_PARSER_BASE_VERSION` bump alone leaves every cold
    /// parser test green, so this is the regression that pins it.
    #[test]
    #[serial_test::serial]
    fn test_kilocode_stale_parser_cache_is_rejected_and_rebuilt_with_same_fingerprint() {
        let temp_home = TempDir::new().unwrap();
        let _cache_env = sandbox_cache_env(temp_home.path());
        let source_home = TempDir::new().unwrap();
        let task_dir = PathBuf::from(
            ClientId::KiloCode
                .data()
                .resolve_path_with_env_strategy(&source_home.path().to_string_lossy(), false),
        )
        .join("task-warm");
        std::fs::create_dir_all(&task_dir).unwrap();
        let ui_path = task_dir.join("ui_messages.json");
        std::fs::write(
            &ui_path,
            r#"[{"type":"say","say":"api_req_started","ts":1748038758034,"text":"{\"cost\":0.25,\"tokensIn\":1000,\"tokensOut\":10,\"cacheReads\":600,\"cacheWrites\":100,\"apiProtocol\":\"openai\"}"}]"#,
        )
        .unwrap();
        std::fs::write(
            task_dir.join("api_conversation_history.json"),
            "<environment_details>\n<model>anthropic/claude-sonnet-4</model>\n</environment_details>",
        )
        .unwrap();

        let fingerprint =
            match SourceFingerprint::check_roo_path_samples_only(&ui_path, None).unwrap() {
                FingerprintStatus::Changed(fingerprint) => fingerprint,
                FingerprintStatus::Unchanged => {
                    panic!("an uncached source must build a fingerprint")
                }
            };
        let identity = CacheIdentity::for_client(ClientId::KiloCode);
        let stale_identity = CacheIdentity {
            namespace: identity.namespace,
            parser_version: identity.parser_version.saturating_sub(1),
        };
        // What the pre-fix parser cached for these exact bytes: input gross of
        // cache, provider taken from the wire protocol.
        let stale_message = UnifiedMessage::new(
            "kilocode",
            "anthropic/claude-sonnet-4",
            "openai",
            "task-warm",
            1748038758034,
            TokenBreakdown {
                input: 1000,
                output: 10,
                cache_read: 600,
                cache_write: 100,
                cache_write_1h: 0,
                reasoning: 0,
            },
            0.25,
        );
        let stale_entry = CachedSourceEntry::new(
            stale_identity,
            &ui_path,
            fingerprint.clone(),
            vec![stale_message],
            Vec::new(),
            None,
        );
        let stale_shard = cache_shard_path(identity, &ui_path);
        ensure_cache_dir(stale_shard.parent().unwrap()).unwrap();
        write_shard_with_limit(
            &stale_shard,
            stale_identity,
            &[stale_entry],
            MAX_CACHE_SHARD_BYTES,
        )
        .unwrap();

        let loaded = SourceMessageCache::load();
        assert!(
            loaded.get(identity, &ui_path).is_none(),
            "a shard written at the previous parser version must not be served"
        );

        let parsed = crate::parse_all_messages_with_pricing_with_env_strategy(
            source_home.path().to_str().unwrap(),
            &["kilocode".to_string()],
            None,
            false,
            &crate::scanner::ScannerSettings::default(),
        );
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].tokens.input, 300, "cache overlap must be removed");
        assert_eq!(parsed[0].tokens.cache_read, 600);
        assert_eq!(parsed[0].tokens.cache_write, 100);
        assert_eq!(parsed[0].provider_id, "anthropic");
        assert!(
            matches!(
                SourceFingerprint::check_roo_path_samples_only(&ui_path, Some(&fingerprint)),
                Some(FingerprintStatus::Unchanged)
            ),
            "parser-version invalidation must not require a source rewrite"
        );

        let rebuilt = SourceMessageCache::load();
        let cached = rebuilt
            .get(identity, &ui_path)
            .expect("the reparsed entry should be persisted at the current version");
        assert_eq!(cached.parser_version, identity.parser_version);
        assert_eq!(cached.fingerprint, fingerprint);
        assert_eq!(cached.messages.len(), 1);
        assert_eq!(cached.messages[0].tokens.input, 300);
        assert_eq!(cached.messages[0].provider_id, "anthropic");
    }

    /// Exact versions after this change, so a later edit cannot silently
    /// collide a member with the version it is replacing. The shared base
    /// moved 2 -> 3, so Roo/Kilo Code land on 3 and Cline keeps its own
    /// offset; Kilo CLI moves by its own offset instead. Cline's offset then
    /// moved 3 -> 4 when its manifest-inherited billing evidence became
    /// session-level, so it lands on 7.
    #[test]
    fn test_roo_kilo_family_parser_versions_after_cache_overlap_fix() {
        assert_eq!(parser_version(ClientId::RooCode), 3);
        assert_eq!(parser_version(ClientId::KiloCode), 3);
        assert_eq!(parser_version(ClientId::Cline), 7);
        assert_eq!(parser_version(ClientId::Kilo), 2);
    }

    /// A warm v1 entry for a `base3-free*` chat holds no rows — that is what
    /// the pre-fix marker cached for these exact bytes — and its fingerprint
    /// stays valid because the file never changed. Nothing but the parser
    /// version can reject it.
    ///
    /// The empty payload is re-parsed rather than served regardless (see
    /// `load_or_parse_resumable_source`), so this also pins that the recovery
    /// does not depend on the bump; the bump's own job is the derived-total
    /// cache, pinned by `test_codebuff_chat_family_bump_moves_the_parser_generation`
    /// below. Seeding through `write_shard_with_limit` writes the predecessor's
    /// envelope, which is the level an upgrading user actually hits.
    #[test]
    #[serial_test::serial]
    fn test_freebuff_stale_empty_cache_is_rejected_and_rebuilt_with_same_fingerprint() {
        let cache_home = TempDir::new().unwrap();
        let _cache_env = sandbox_cache_env(cache_home.path());
        let source_home = TempDir::new().unwrap();
        let manicode = source_home.path().join(".config").join("manicode");
        let chat_dir = manicode
            .join("projects")
            .join("proj")
            .join("chats")
            .join("2026-10-30T14-43-08.442Z");
        std::fs::create_dir_all(&chat_dir).unwrap();
        std::fs::write(
            manicode.join("settings.json"),
            r#"{"freebuffModel":"openai/gpt-6.1-terra"}"#,
        )
        .unwrap();
        let messages_path = chat_dir.join("chat-messages.json");
        std::fs::write(
            &messages_path,
            r#"[
                { "variant": "user", "content": "hello world", "timestamp": "2026-10-30T14:43:08.442Z" },
                { "variant": "ai", "content": "", "blocks": [ { "type": "text", "content": "Hello there, friend!" } ],
                  "timestamp": "2026-10-30T14:43:09.442Z",
                  "metadata": { "runState": { "sessionState": { "mainAgentState": {
                      "agentType": "base3-free-catalog" } } } } }
            ]"#,
        )
        .unwrap();

        let identity = CacheIdentity::for_client(ClientId::Freebuff);
        // The lane fingerprints through `check_path_samples_only`, which stores
        // a zeroed `content_hash` sentinel; seeding with `from_path`'s real
        // content hash would make the stored entry differ from a rebuilt one
        // for reasons that have nothing to do with the version bump.
        let fingerprint = match SourceFingerprint::check_path_samples_only(&messages_path, None) {
            Some(FingerprintStatus::Changed(fingerprint)) => fingerprint,
            Some(FingerprintStatus::Unchanged) => {
                panic!("an uncached source must build a fingerprint")
            }
            None => panic!("the source must be readable"),
        };
        let stale_identity = CacheIdentity {
            namespace: identity.namespace,
            parser_version: identity.parser_version.saturating_sub(1),
        };
        let stale_entry = CachedSourceEntry::new(
            stale_identity,
            &messages_path,
            fingerprint.clone(),
            Vec::new(),
            Vec::new(),
            None,
        );
        let stale_shard = cache_shard_path(identity, &messages_path);
        ensure_cache_dir(stale_shard.parent().unwrap()).unwrap();
        write_shard_with_limit(
            &stale_shard,
            stale_identity,
            &[stale_entry],
            MAX_CACHE_SHARD_BYTES,
        )
        .unwrap();

        assert!(
            SourceMessageCache::load()
                .get(identity, &messages_path)
                .is_none(),
            "a shard written at the previous parser version must not be served"
        );

        let scan = || {
            crate::parse_all_messages_with_pricing_with_env_strategy(
                source_home.path().to_str().unwrap(),
                &["freebuff".to_string()],
                None,
                false,
                &crate::scanner::ScannerSettings::default(),
            )
        };
        let scanned = scan();
        assert_eq!(
            scanned.len(),
            1,
            "the estimated row must be recovered from the empty warm entry"
        );
        assert_eq!(scanned[0].client, "freebuff");
        assert_eq!(scanned[0].model_id, "openai/gpt-6.1-terra");
        // "Hello there, friend!" is 20 chars (5 estimated output tokens);
        // "hello world" is 11 chars (3 estimated input tokens).
        assert_eq!(scanned[0].tokens.output, 5);
        assert_eq!(scanned[0].tokens.input, 3);
        assert!(
            matches!(
                SourceFingerprint::check_path_samples_only(&messages_path, Some(&fingerprint)),
                Some(FingerprintStatus::Unchanged)
            ),
            "parser-version invalidation must not require a source rewrite"
        );

        let cached = SourceMessageCache::load()
            .get(identity, &messages_path)
            .expect("the reparsed entry should be persisted at the current version");
        assert_eq!(cached.parser_version, identity.parser_version);
        assert_eq!(cached.fingerprint, fingerprint);
        assert_eq!(cached.messages.len(), 1);

        // The repair has to land on disk, not just in this scan: an upgrading
        // user runs once and the next run is warm.
        assert_eq!(
            scan(),
            scanned,
            "the warm scan must agree with the cold one"
        );
    }

    /// The other half of the shared scan: the Codebuff lane must keep
    /// reporting nothing for a Freebuff-marked chat, warm entry or not. A
    /// marker that widened to any `base3*` root would put an estimated
    /// Freebuff row into a Codebuff-only user's breakdown here.
    #[test]
    #[serial_test::serial]
    fn test_codebuff_lane_does_not_claim_a_freebuff_chat_warm() {
        let cache_home = TempDir::new().unwrap();
        let _cache_env = sandbox_cache_env(cache_home.path());
        let source_home = TempDir::new().unwrap();
        let manicode = source_home.path().join(".config").join("manicode");
        let chat_dir = manicode
            .join("projects")
            .join("proj")
            .join("chats")
            .join("2026-10-30T14-43-08.442Z");
        std::fs::create_dir_all(&chat_dir).unwrap();
        std::fs::write(
            manicode.join("settings.json"),
            r#"{"freebuffModel":"openai/gpt-6.1-terra"}"#,
        )
        .unwrap();
        let messages_path = chat_dir.join("chat-messages.json");
        std::fs::write(
            &messages_path,
            r#"[
                { "variant": "user", "content": "hello world", "timestamp": "2026-10-30T14:43:08.442Z" },
                { "variant": "ai", "content": "", "blocks": [ { "type": "text", "content": "Hello there, friend!" } ],
                  "timestamp": "2026-10-30T14:43:09.442Z",
                  "metadata": { "runState": { "sessionState": { "mainAgentState": {
                      "agentType": "base3-free-catalog" } } } } }
            ]"#,
        )
        .unwrap();

        let identity = CacheIdentity::for_client(ClientId::Codebuff);
        let stale_identity = CacheIdentity {
            namespace: identity.namespace,
            parser_version: identity.parser_version.saturating_sub(1),
        };
        let stale_entry = CachedSourceEntry::new(
            stale_identity,
            &messages_path,
            SourceFingerprint::from_path(&messages_path).unwrap(),
            Vec::new(),
            Vec::new(),
            None,
        );
        let stale_shard = cache_shard_path(identity, &messages_path);
        ensure_cache_dir(stale_shard.parent().unwrap()).unwrap();
        write_shard_with_limit(
            &stale_shard,
            stale_identity,
            &[stale_entry],
            MAX_CACHE_SHARD_BYTES,
        )
        .unwrap();

        // Cold and warm: the Codebuff lane owns chats with authoritative usage,
        // and this one has none.
        for attempt in ["cold", "warm"] {
            let scanned = crate::parse_all_messages_with_pricing_with_env_strategy(
                source_home.path().to_str().unwrap(),
                &["codebuff".to_string()],
                None,
                false,
                &crate::scanner::ScannerSettings::default(),
            );
            assert!(
                scanned.is_empty(),
                "the {attempt} Codebuff scan must not claim a Freebuff chat, got {scanned:?}"
            );
        }
    }

    #[test]
    fn model_prefix_folding_generation_fixture() {
        // Captured at main 4b5581bf before the folding suffix was added:
        // parser_generation() == 13_118_109_051_034_715_285. Freeze its input
        // roster, not today's parser_version() values: an unrelated bump
        // (such as Devin's) must not hide removal of the folding byte.
        const PRE_FOLD_GENERATION: u64 = 13_118_109_051_034_715_285;
        const POST_FOLD_GENERATION: u64 = 1_921_279_416_654_366_588;
        const PRE_FOLD_VERSIONS: &[u32] = &[
            3,  // OpenCode
            2,  // Claude
            20, // Codex
            6,  // Cursor
            1,  // Gemini
            2,  // Amp
            10, // Droid
            8,  // OpenClaw
            8,  // Pi
            5,  // Kimi
            3,  // Qwen
            3,  // RooCode
            3,  // KiloCode
            1,  // Mux
            2,  // Kilo
            1,  // Crush
            4,  // Hermes
            12, // Copilot
            1,  // Goose
            2,  // Codebuff
            1,  // Antigravity
            1,  // Zed
            3,  // Kiro
            1,  // Trae
            1,  // Warp
            7,  // Cline
            1,  // Gjc
            9,  // Grok
            8,  // Jcode
            1,  // CommandCode
            6,  // MiMoCode
            1,  // AntigravityCli
            3,  // Junie
            3,  // Zcode
            3,  // OpenCodeReview
            3,  // CodeBuddy
            3,  // WorkBuddy
            5,  // DevinCli
            2,  // DevinDesktop
            7,  // Senpi
            2,  // Augment
            7,  // Kimchi
            4,  // Reasonix
            9,  // PrimeAgent
            2,  // Freebuff
            2,  // CherryStudio
            10, // Dsh
            1,  // Mcode
            3,  // Fx
            7,  // Omp
            1,  // LmStudio
            2,  // Unsloth
            2,  // Hindsight
            6,  // MiMoDesktop
            3,  // Muse
            1,  // AntigravityExtension
            1,  // Aside
            1,  // Vibe
            5,  // Proma
            2,  // Bb
        ];
        let generation = parser_generation_for_versions(PRE_FOLD_VERSIONS.iter().copied(), 4, None);
        assert_ne!(generation, PRE_FOLD_GENERATION);
        assert_eq!(
            generation, POST_FOLD_GENERATION,
            "the folding suffix must invalidate this fixed pre-fold parser roster"
        );
    }

    /// The bump is what makes the fix visible to a warm TUI. Its aggregate
    /// cache is admitted on `parser_generation()` alone, and that value is
    /// derived from every client's `parser_version()`; a base that did not
    /// move would let the pre-fix totals be painted even though the source
    /// scan now reports rows.
    ///
    /// The pre-bump generation is pinned as a literal rather than derived from
    /// the current versions, because deriving it would make this pass even if
    /// the bump were removed — the value would simply follow whatever the
    /// constant said. `13555121629452759766` is what `parser_generation()`
    /// returned with `CODEBUFF_CHAT_PARSER_BASE_VERSION` at 1, measured by
    /// running it before the bump. A later edit that reuses v1 for this family
    /// lands back on that number and fails here.
    #[test]
    fn test_codebuff_chat_family_bump_moves_the_parser_generation() {
        const PRE_BUMP_GENERATION: u64 = 13_555_121_629_452_759_766;

        assert_eq!(parser_version(ClientId::Codebuff), 2);
        assert_eq!(parser_version(ClientId::Freebuff), 2);
        assert_ne!(
            parser_generation(),
            PRE_BUMP_GENERATION,
            "the bump must change the generation, or a warm TUI keeps painting \
             the pre-fix totals"
        );
    }

    #[test]
    fn test_antigravity_family_bump_moves_the_parser_generation() {
        assert_eq!(parser_version(ClientId::Antigravity), 3);
        assert_eq!(parser_version(ClientId::AntigravityCli), 5);
        assert_eq!(parser_version(ClientId::AntigravityExtension), 4);

        for stale_version in [1, 2, 3, 4] {
            let stale_generation = parser_generation_for_versions(
                ClientId::ALL.iter().copied().map(|c| {
                    if (c == ClientId::Antigravity && stale_version < 3)
                        || (c == ClientId::AntigravityCli && stale_version < 5)
                        || (c == ClientId::AntigravityExtension && stale_version < 4)
                    {
                        stale_version
                    } else {
                        parser_version(c)
                    }
                }),
                CLAUDE_RETAINED_PARSE_GENERATION,
                Some(CacheIdentity::zed_observed().parser_version),
            );
            assert_ne!(
                parser_generation(),
                stale_generation,
                "bumping Antigravity DB family to base v4 must invalidate v{stale_version} parser_generation(), \
                 preventing stale warm caches from reusing pre-transcript totals"
            );
        }
    }

    #[test]
    #[serial_test::serial]
    fn test_antigravity_previous_cache_entries_invalidate_and_reparse_orchestrator_aliases() {
        let cache_home = TempDir::new().unwrap();
        let source_home = TempDir::new().unwrap();
        let _cache_env = sandbox_cache_env(cache_home.path());
        let source_home_str = source_home.path().to_str().unwrap();

        let cli_dir = std::path::PathBuf::from(
            ClientId::AntigravityCli
                .data()
                .resolve_path_with_env_strategy(source_home_str, false),
        );
        let ext_dir = std::path::PathBuf::from(
            ClientId::AntigravityExtension
                .data()
                .resolve_path_with_env_strategy(source_home_str, false),
        );
        let jsonl_dir = std::path::PathBuf::from(
            ClientId::Antigravity
                .data()
                .resolve_path_with_env_strategy(source_home_str, false),
        );
        std::fs::create_dir_all(&cli_dir).unwrap();
        std::fs::create_dir_all(&ext_dir).unwrap();
        std::fs::create_dir_all(&jsonl_dir).unwrap();

        let cli_db = cli_dir.join("orchestrator-cli.db");
        crate::sessions::antigravity_cli::write_test_conversation_for_cache(
            &cli_db,
            &[
                (
                    Some("gemini-flash-worker-agy"),
                    Some("Gemini 4 Hydrogen (Orchestrator)"),
                    "cli-resp-0",
                ),
                (
                    Some("gemini-pro-orchestrator-neon"),
                    Some("Orchestrator (Neon)"),
                    "cli-resp-1",
                ),
                (
                    Some("gemini-pro-orchestrator-g1-pro"),
                    Some("Orchestrator (Argon)"),
                    "cli-resp-2",
                ),
                (None, Some("Orchestrator (Argon)"), "cli-resp-3"),
            ],
        );

        let ext_db = ext_dir.join("orchestrator-ext.db");
        crate::sessions::antigravity_cli::write_test_conversation_for_cache(
            &ext_db,
            &[(
                Some("gemini-pro-orchestrator-g1-pro"),
                Some("Orchestrator (Argon)"),
                "ext-resp-0",
            )],
        );

        let jsonl_path = jsonl_dir.join("sess-orchestrator.jsonl");
        std::fs::write(
            &jsonl_path,
            concat!(
                r#"{"type":"usage","formatVersion":2,"sessionId":"sess-orch","modelId":"gemini-pro-orchestrator-neon","responseId":"jsonl-resp-0","timestamp":1776000000000,"input":500,"responseOutputTokens":300,"cacheRead":1000,"reasoning":40}"#,
                "\n"
            ),
        )
        .unwrap();

        for (client, path, stale_model) in [
            (ClientId::AntigravityCli, &cli_db, "gemini-flash-worker-agy"),
            (
                ClientId::AntigravityExtension,
                &ext_db,
                "gemini-pro-orchestrator-g1-pro",
            ),
            (
                ClientId::Antigravity,
                &jsonl_path,
                "gemini-pro-orchestrator-neon",
            ),
        ] {
            let current_identity = CacheIdentity::for_client(client);
            let version = parser_version(client);
            assert_eq!(current_identity.parser_version, version);
            let stale_identity = CacheIdentity {
                namespace: current_identity.namespace,
                parser_version: current_identity.parser_version - 1,
            };
            let fingerprint = SourceFingerprint::from_path(path).unwrap();
            let stale_message = UnifiedMessage::new(
                client.as_str(),
                stale_model,
                "antigravity",
                "sess-orch",
                1_776_000_000_000,
                crate::TokenBreakdown {
                    input: 500,
                    output: 300,
                    cache_read: 1000,
                    reasoning: 40,
                    ..Default::default()
                },
                0.0,
            );
            let stale_entry = CachedSourceEntry::new(
                stale_identity,
                path,
                fingerprint,
                vec![stale_message],
                Vec::new(),
                None,
            );
            let stale_path = cache_shard_path(current_identity, path);
            ensure_cache_dir(stale_path.parent().unwrap()).unwrap();
            write_shard_with_limit(
                &stale_path,
                stale_identity,
                &[stale_entry],
                MAX_CACHE_SHARD_BYTES,
            )
            .unwrap();
            assert!(
                SourceMessageCache::load()
                    .get(current_identity, path)
                    .is_none(),
                "previous entry for {client:?} must not match v{version} lookup identity"
            );
        }

        let messages = crate::parse_all_messages_with_pricing_with_env_strategy(
            source_home_str,
            &[
                "antigravity".to_string(),
                "antigravity-cli".to_string(),
                "antigravity-extension".to_string(),
            ],
            None,
            false,
            &crate::scanner::ScannerSettings::default(),
        );
        assert_eq!(messages.len(), 6);

        let by_dedup_key: std::collections::HashMap<&str, &UnifiedMessage> = messages
            .iter()
            .filter_map(|msg| msg.dedup_key.as_deref().map(|key| (key, msg)))
            .collect();
        assert_eq!(by_dedup_key.len(), 6);
        assert_eq!(
            by_dedup_key["cli-resp-0"].model_id.as_str(),
            "gemini-4-hydrogen"
        );
        assert_eq!(
            by_dedup_key["cli-resp-1"].model_id.as_str(),
            "gemini-4-neon"
        );
        assert_eq!(
            by_dedup_key["cli-resp-2"].model_id.as_str(),
            "gemini-4-argon"
        );
        assert_eq!(
            by_dedup_key["cli-resp-3"].model_id.as_str(),
            "gemini-4-argon"
        );
        assert_eq!(
            by_dedup_key["ext-resp-0"].model_id.as_str(),
            "gemini-4-argon"
        );
        assert_eq!(
            by_dedup_key["jsonl-resp-0"].model_id.as_str(),
            "gemini-4-neon"
        );

        for msg in &messages {
            assert_eq!(msg.provider_id.as_str(), "google");
            assert_ne!(msg.model_id.as_str(), "gemini-flash-worker-agy");
            assert_ne!(msg.model_id.as_str(), "gemini-pro-orchestrator-neon");
            assert_ne!(msg.model_id.as_str(), "gemini-pro-orchestrator-g1-pro");
            assert_ne!(msg.model_id.as_str(), "unknown");
        }
    }

    #[test]
    fn test_claude_sidechain_fingerprint_tracks_nested_parent_session_changes() {
        let dir = TempDir::new().unwrap();
        let project_dir = dir.path().join("projects/project-one");
        let sidechain_path = project_dir
            .join("parent-session/subagents")
            .join("agent-child.jsonl");
        std::fs::create_dir_all(sidechain_path.parent().unwrap()).unwrap();
        std::fs::write(
            &sidechain_path,
            concat!(
                r#"{"type":"assistant","isSidechain":true,"sessionId":"parent-session","agentId":"child","timestamp":"2026-01-01T00:00:00Z","requestId":"req-1","message":{"id":"msg-1","model":"claude-sonnet-4","usage":{"input_tokens":1,"output_tokens":1}}}"#,
                "\n"
            ),
        )
        .unwrap();

        let parent_path =
            crate::sessions::claudecode::parent_session_paths_for_cache(&sidechain_path)
                .into_iter()
                .next()
                .unwrap();
        assert_eq!(parent_path, project_dir.join("parent-session.jsonl"));
        let base =
            SourceFingerprint::from_claude_code_path_with_home(&sidechain_path, None).unwrap();

        std::fs::write(&parent_path, b"parent transcript 1\n").unwrap();
        let with_parent =
            SourceFingerprint::from_claude_code_path_with_home(&sidechain_path, None).unwrap();
        assert_ne!(base, with_parent);

        std::fs::write(&parent_path, b"parent transcript 2\n").unwrap();
        let updated_parent =
            SourceFingerprint::from_claude_code_path_with_home(&sidechain_path, None).unwrap();
        assert_ne!(with_parent, updated_parent);
    }

    #[test]
    fn test_claude_sidechain_fingerprint_tracks_flat_parent_session_changes() {
        let dir = TempDir::new().unwrap();
        let project_dir = dir.path().join("projects/project-one");
        std::fs::create_dir_all(&project_dir).unwrap();
        let sidechain_path = project_dir.join("agent-child.jsonl");
        let mut sidechain = format!("{}\n", "x".repeat(4096)).repeat(65);
        sidechain.push_str(concat!(
            r#"{"type":"assistant","isSidechain":true,"sessionId":"flat-parent","agentId":"child","timestamp":"2026-01-01T00:00:00Z","requestId":"req-1","message":{"id":"msg-1","model":"claude-sonnet-4","usage":{"input_tokens":1,"output_tokens":1}}}"#,
            "\n"
        ));
        std::fs::write(&sidechain_path, sidechain).unwrap();

        let parent_path =
            crate::sessions::claudecode::parent_session_paths_for_cache(&sidechain_path)
                .into_iter()
                .next()
                .unwrap();
        assert_eq!(parent_path, project_dir.join("flat-parent.jsonl"));
        let base =
            SourceFingerprint::from_claude_code_path_with_home(&sidechain_path, None).unwrap();

        std::fs::write(&parent_path, b"flat parent 1\n").unwrap();
        let with_parent =
            SourceFingerprint::from_claude_code_path_with_home(&sidechain_path, None).unwrap();
        assert_ne!(base, with_parent);

        std::fs::write(&parent_path, b"flat parent 2\n").unwrap();
        let updated_parent =
            SourceFingerprint::from_claude_code_path_with_home(&sidechain_path, None).unwrap();
        assert_ne!(with_parent, updated_parent);
    }

    #[test]
    fn test_claude_sidechain_warm_check_reuses_cached_parent_dependencies() {
        let dir = TempDir::new().unwrap();
        let project_dir = dir.path().join("projects/project-one");
        std::fs::create_dir_all(&project_dir).unwrap();
        let sidechain_path = project_dir.join("agent-child.jsonl");
        let mut sidechain = format!("{}\n", "x".repeat(4096)).repeat(65);
        sidechain.push_str(concat!(
            r#"{"type":"assistant","isSidechain":true,"sessionId":"flat-parent","agentId":"child","timestamp":"2026-01-01T00:00:00Z","requestId":"req-1","message":{"id":"msg-1","model":"claude-sonnet-4","usage":{"input_tokens":1,"output_tokens":1}}}"#,
            "\n"
        ));
        std::fs::write(&sidechain_path, sidechain).unwrap();

        let cached =
            SourceFingerprint::from_claude_code_path_with_home(&sidechain_path, None).unwrap();
        let parent_path = project_dir.join("flat-parent.jsonl");
        assert!(cached.related_files.iter().any(|related| {
            related.suffix == "parent-session-0.jsonl"
                && related.path.to_path_buf() == parent_path
                && !related.exists
        }));
        assert!(matches!(
            SourceFingerprint::check_claude_code_path_with_home_samples_only(
                &sidechain_path,
                Some(&cached),
                None,
            ),
            Some(FingerprintStatus::Unchanged)
        ));

        std::fs::write(&parent_path, b"parent transcript\n").unwrap();
        assert!(matches!(
            SourceFingerprint::check_claude_code_path_with_home_samples_only(
                &sidechain_path,
                Some(&cached),
                None,
            ),
            Some(FingerprintStatus::Changed(_))
        ));
    }

    #[test]
    fn test_claude_code_fingerprint_tracks_meta_sidecar_changes() {
        let dir = TempDir::new().unwrap();
        let jsonl_path = dir.path().join("agent-abc123.jsonl");
        std::fs::write(&jsonl_path, b"jsonl-content").unwrap();

        // No meta sidecar → baseline fingerprint
        let base = SourceFingerprint::from_claude_code_path_with_home(&jsonl_path, None).unwrap();

        // Add meta sidecar → fingerprint changes
        let meta_path = dir.path().join("agent-abc123.meta.json");
        std::fs::write(&meta_path, br#"{"agentType":"explore"}"#).unwrap();
        let with_meta =
            SourceFingerprint::from_claude_code_path_with_home(&jsonl_path, None).unwrap();
        assert_ne!(
            base, with_meta,
            "Adding meta sidecar should change fingerprint"
        );

        // Update meta sidecar → fingerprint changes again
        std::fs::write(&meta_path, br#"{"agentType":"executor"}"#).unwrap();
        let updated_meta =
            SourceFingerprint::from_claude_code_path_with_home(&jsonl_path, None).unwrap();
        assert_ne!(
            with_meta, updated_meta,
            "Updating meta sidecar should change fingerprint"
        );

        // Main session file (no agent- prefix) → unaffected by unrelated meta files
        let main_path = dir.path().join("session-uuid.jsonl");
        std::fs::write(&main_path, b"main-session").unwrap();
        let main_fp1 =
            SourceFingerprint::from_claude_code_path_with_home(&main_path, None).unwrap();
        // Create a meta file with the main session stem (unlikely in practice)
        let main_meta = dir.path().join("session-uuid.meta.json");
        std::fs::write(&main_meta, br#"{"agentType":"x"}"#).unwrap();
        let main_fp2 =
            SourceFingerprint::from_claude_code_path_with_home(&main_path, None).unwrap();
        assert_ne!(
            main_fp1, main_fp2,
            "Claude Code fingerprints always track .meta.json if it exists"
        );
    }

    #[test]
    fn test_claude_code_fingerprint_tracks_cc_mirror_variant_metadata_changes() {
        let dir = TempDir::new().unwrap();
        let variant_dir = dir.path().join(".cc-mirror/kimi-code");
        let config_dir = variant_dir.join("config");
        let project_dir = config_dir.join("projects/project-one");
        std::fs::create_dir_all(&project_dir).unwrap();
        let jsonl_path = project_dir.join("session.jsonl");
        std::fs::write(&jsonl_path, b"jsonl-content").unwrap();

        let variant_path = variant_dir.join("variant.json");
        std::fs::write(
            &variant_path,
            format!(
                r#"{{"name":"kimi-code","provider":"kimi","configDir":{}}}"#,
                json_path_literal(&config_dir)
            ),
        )
        .unwrap();
        let with_kimi =
            SourceFingerprint::from_claude_code_path_with_home(&jsonl_path, None).unwrap();

        std::fs::write(
            &variant_path,
            format!(
                r#"{{"name":"kimi-code","provider":"minimax","configDir":{}}}"#,
                json_path_literal(&config_dir)
            ),
        )
        .unwrap();
        let with_minimax =
            SourceFingerprint::from_claude_code_path_with_home(&jsonl_path, None).unwrap();

        assert_ne!(
            with_kimi, with_minimax,
            "Changing cc-mirror provider metadata should invalidate parsed Claude cache entries"
        );
    }

    #[test]
    fn test_claude_code_fingerprint_tracks_cc_mirror_custom_config_dir_metadata_changes() {
        let dir = TempDir::new().unwrap();
        let variant_dir = dir.path().join(".cc-mirror/kimi-code");
        let config_dir = dir.path().join("mirror-configs/kimi-code");
        let project_dir = config_dir.join("projects/project-one");
        std::fs::create_dir_all(&project_dir).unwrap();
        let jsonl_path = project_dir.join("session.jsonl");
        std::fs::write(&jsonl_path, b"jsonl-content").unwrap();

        std::fs::create_dir_all(&variant_dir).unwrap();
        let variant_path = variant_dir.join("variant.json");
        std::fs::write(
            &variant_path,
            format!(
                r#"{{"name":"kimi-code","provider":"kimi","configDir":{}}}"#,
                json_path_literal(&config_dir)
            ),
        )
        .unwrap();
        let with_kimi =
            SourceFingerprint::from_claude_code_path_with_home(&jsonl_path, Some(dir.path()))
                .unwrap();

        std::fs::write(
            &variant_path,
            format!(
                r#"{{"name":"kimi-code","provider":"minimax","configDir":{}}}"#,
                json_path_literal(&config_dir)
            ),
        )
        .unwrap();
        let with_minimax =
            SourceFingerprint::from_claude_code_path_with_home(&jsonl_path, Some(dir.path()))
                .unwrap();

        assert_ne!(
            with_kimi, with_minimax,
            "Changing cc-mirror metadata should invalidate cache entries for custom configDir layouts"
        );
    }

    #[test]
    fn test_codex_incremental_cache_requires_newline_boundary() {
        let file = write_temp_file(b"line-1\nline-2");

        assert!(build_codex_incremental_cache(
            file.path(),
            file.as_file().metadata().unwrap().len(),
            CodexParseState::default(),
        )
        .is_none());
    }

    #[test]
    fn test_codex_prefix_matches_rejects_middle_rewrite_with_same_tail() {
        let file = write_temp_file(b"aaaa\nbbbb\ncccc\n");
        let fingerprint = SourceFingerprint::from_path(file.path()).unwrap();
        let incremental_cache = build_codex_incremental_cache(
            file.path(),
            fingerprint.size,
            CodexParseState::default(),
        )
        .unwrap();

        std::fs::write(file.path(), b"aaaa\nzzzz\ncccc\nmore\n").unwrap();

        let current = changed_rollout(file.path(), &fingerprint);
        assert!(codex_append_fingerprint(file.path(), &incremental_cache, current).is_none());
    }

    #[test]
    fn test_codex_prefix_matches_rejects_large_unsampled_rewrite() {
        let mut original = vec![b'a'; 128 * 1024];
        original.extend_from_slice(b"\n");
        let file = write_temp_file(&original);
        let fingerprint = SourceFingerprint::from_path(file.path()).unwrap();
        let incremental_cache = build_codex_incremental_cache(
            file.path(),
            fingerprint.size,
            CodexParseState::default(),
        )
        .unwrap();

        let mut rewritten = original.clone();
        rewritten[73 * 1024] = b'z';
        rewritten.extend_from_slice(b"appended\n");
        std::fs::write(file.path(), rewritten).unwrap();

        let current = changed_rollout(file.path(), &fingerprint);
        assert!(codex_append_fingerprint(file.path(), &incremental_cache, current).is_none());
    }

    fn micode_test_metadata() -> crate::sessions::micode::MiMoRowMetadata {
        crate::sessions::micode::MiMoRowMetadata {
            session_created_bits: Some(1_780_000_000_000.0f64.to_bits()),
            row: crate::sessions::opencode_schema::OpenCodeRowMetadata {
                created_bits: 1_780_000_000_000.125f64.to_bits(),
                completed_bits: Some(1_780_000_000_050.625f64.to_bits()),
                has_embedded_id: true,
            },
        }
    }

    fn claude_checkpointed_entry(dir: &TempDir) -> CachedSourceEntry {
        let source = dir.path().join("session.jsonl");
        std::fs::write(
            &source,
            r#"{"type":"assistant","timestamp":"2026-10-01T10:00:01.000Z","requestId":"req_a","message":{"id":"msg_a","model":"claude-sonnet-4-5","usage":{"input_tokens":3,"output_tokens":1}}}
"#,
        )
        .unwrap();
        let parsed = crate::sessions::claudecode::parse_claude_file_with_checkpoint(&source, None);
        assert!(parsed.checkpoint.is_some());
        CachedSourceEntry::new_with_retained_message_keys(
            CacheIdentity::for_client(ClientId::Claude),
            &source,
            SourceFingerprint::from_path(&source).unwrap(),
            parsed.messages,
            &HashSet::new(),
        )
        .with_claude_checkpoint(parsed.checkpoint)
    }

    #[test]
    fn namespace_envelope_versions_never_collide_with_the_generic_layout() {
        // Mirrors the const assertions beside the constants: read_shard
        // dispatches Copilot by namespace and MiMo/Claude by version, so a
        // generic-layout shard must not carry any namespace envelope's number.
        for version in [
            MICODE_CACHE_FORMAT_VERSION,
            COPILOT_CACHE_FORMAT_VERSION,
            CLAUDE_CACHE_FORMAT_VERSION,
        ] {
            assert_ne!(
                version, CACHE_FORMAT_VERSION,
                "a namespace envelope version must never equal the generic one"
            );
        }
        assert_ne!(
            MICODE_CACHE_FORMAT_VERSION, CLAUDE_CACHE_FORMAT_VERSION,
            "MiMo's version branch runs first and rejects other namespaces"
        );
    }

    #[test]
    fn claude_and_copilot_envelopes_remain_independent() {
        use crate::sessions::copilot::{ContextOrigin, CopilotContextProvenance};
        let dir = TempDir::new().unwrap();
        let claude = CacheIdentity::for_client(ClientId::Claude);
        let copilot = CacheIdentity::for_client(ClientId::Copilot);
        let claude_entry = claude_checkpointed_entry(&dir);
        let source = dir.path().join("copilot.jsonl");
        fs::write(&source, "{}").unwrap();
        let mut copilot_entry = test_entry(copilot, &source, "copilot-session");
        copilot_entry.messages[0].copilot_context = Some(CopilotContextProvenance {
            model: ContextOrigin::Missing,
            session: ContextOrigin::Trace,
            agent: ContextOrigin::Record,
            workspace: None,
        });
        let legacy_claude = dir.path().join("claude-v13.bin");
        let legacy_envelope = CachedShardEnvelope {
            format_version: LEGACY_CLAUDE_CACHE_FORMAT_VERSION_V13,
            parser_namespace: claude.namespace.to_string(),
            parser_version: claude.parser_version,
            payload: bincode::options()
                .serialize(&vec![(&claude_entry, &claude_entry.claude_checkpoint)])
                .unwrap(),
        };
        fs::write(
            &legacy_claude,
            bincode::options().serialize(&legacy_envelope).unwrap(),
        )
        .unwrap();
        assert!(matches!(
            read_shard(&legacy_claude, copilot),
            ShardReadStatus::Stale
        ));
        let ShardReadStatus::Loaded(restored) = read_shard(&legacy_claude, claude) else {
            panic!("a v13 Claude envelope must load as current");
        };
        assert_eq!(
            restored[0].claude_checkpoint,
            claude_entry.claude_checkpoint
        );
        assert!(restored[0]
            .messages
            .iter()
            .all(|message| message.claude_entry_uuid == crate::sessions::ClaudeEntryUuid::Unknown));
        for (identity, other, entry) in [
            (claude, copilot, claude_entry),
            (copilot, claude, copilot_entry),
        ] {
            let shard = dir.path().join(format!("{}.bin", identity.namespace));
            write_shard_with_limit(
                &shard,
                identity,
                std::slice::from_ref(&entry),
                MAX_CACHE_SHARD_BYTES,
            )
            .unwrap();
            assert!(matches!(read_shard(&shard, other), ShardReadStatus::Stale));
            let ShardReadStatus::Loaded(restored) = read_shard(&shard, identity) else {
                panic!("namespace-specific envelope must load");
            };
            assert_eq!(restored.len(), 1);
            assert_eq!(restored[0].messages, entry.messages);
            assert_eq!(restored[0].claude_checkpoint, entry.claude_checkpoint);
        }
    }

    #[test]
    fn test_claude_envelope_round_trips_the_checkpoint() {
        let dir = TempDir::new().unwrap();
        let identity = CacheIdentity::for_client(ClientId::Claude);
        let entry = claude_checkpointed_entry(&dir);
        let shard = dir.path().join("shard.bin");
        write_shard_with_limit(
            &shard,
            identity,
            std::slice::from_ref(&entry),
            MAX_CACHE_SHARD_BYTES,
        )
        .unwrap();

        let envelope: CachedShardEnvelope = bincode::options()
            .deserialize_from(BufReader::new(File::open(&shard).unwrap()))
            .unwrap();
        assert_eq!(envelope.format_version, CLAUDE_CACHE_FORMAT_VERSION);
        let ShardReadStatus::Loaded(entries) = read_shard(&shard, identity) else {
            panic!("a Claude envelope loads");
        };
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].claude_checkpoint, entry.claude_checkpoint);
        assert_eq!(entries[0].messages, entry.messages);
        assert!(!entries[0].needs_retention_provenance_migration());

        // A valid bincode mutation of parser state must discard only the
        // checkpoint. The cached messages remain available and a changed file
        // will take the ordinary full-parse path.
        let mut corrupted = entry.clone();
        corrupted
            .claude_checkpoint
            .as_mut()
            .unwrap()
            .corrupt_state_for_test();
        write_shard_with_limit(&shard, identity, &[corrupted], MAX_CACHE_SHARD_BYTES).unwrap();
        let ShardReadStatus::Loaded(entries) = read_shard(&shard, identity) else {
            panic!("a shard with a corrupted checkpoint still loads its messages");
        };
        assert!(entries[0].claude_checkpoint.is_none());
        assert_eq!(entries[0].messages, entry.messages);

        // Only Claude reads it.
        let other = CacheIdentity::for_client(ClientId::Codex);
        let mut foreign = envelope;
        foreign.parser_namespace = other.namespace.to_string();
        foreign.parser_version = other.parser_version;
        std::fs::write(&shard, bincode::options().serialize(&foreign).unwrap()).unwrap();
        assert!(matches!(read_shard(&shard, other), ShardReadStatus::Stale));
    }

    #[test]
    fn test_claude_shard_at_the_shared_format_still_loads_without_a_checkpoint() {
        let dir = TempDir::new().unwrap();
        let identity = CacheIdentity::for_client(ClientId::Claude);
        let entry = claude_checkpointed_entry(&dir);
        // The layout every Claude shard had before the envelope: the entries
        // alone, at CACHE_FORMAT_VERSION.
        let envelope = CachedShardEnvelope {
            format_version: CACHE_FORMAT_VERSION,
            parser_namespace: identity.namespace.to_string(),
            parser_version: identity.parser_version,
            payload: bincode::options().serialize(&vec![&entry]).unwrap(),
        };
        let shard = dir.path().join("shard.bin");
        std::fs::write(&shard, bincode::options().serialize(&envelope).unwrap()).unwrap();

        let ShardReadStatus::Loaded(entries) = read_shard(&shard, identity) else {
            panic!("a format-{CACHE_FORMAT_VERSION} Claude shard still loads");
        };
        assert_eq!(entries.len(), 1);
        // The layout predates entry uuids, so the rows load without them.
        let mut expected_messages = entry.messages.clone();
        for message in &mut expected_messages {
            message.claude_entry_uuid = crate::sessions::ClaudeEntryUuid::Unknown;
        }
        assert_eq!(entries[0].messages, expected_messages);
        assert_eq!(
            entries[0].fallback_timestamp_indices, entry.fallback_timestamp_indices,
            "retention provenance survives"
        );
        assert!(entries[0].claude_checkpoint.is_none());
    }

    #[test]
    fn test_micode_metadata_keeps_exact_current_entry_bytes() {
        let source = write_temp_file(b"{}\n");
        let identity = CacheIdentity::for_client(ClientId::Claude);
        let entry = test_entry(identity, source.path(), "session")
            .with_micode_metadata(vec![micode_test_metadata()]);
        // Bincode struct fields are positional. This tuple is the exact
        // current entry layout, proving the serde-skipped in-memory
        // micode_metadata field contributes no bytes to the payload.
        let current = (
            &entry.parser_namespace,
            entry.parser_version,
            &entry.path,
            &entry.fingerprint,
            &entry.messages,
            &entry.fallback_timestamp_indices,
            &entry.codex_incremental,
            &entry.prime_accounting,
            &entry.opencode_incremental,
            entry.billing_identity_generation,
        );
        let bytes = bincode::options().serialize(&entry).unwrap();
        assert_eq!(bytes, bincode::options().serialize(&current).unwrap());
        let decoded: CachedSourceEntry = bincode::options().deserialize(&bytes).unwrap();
        assert!(decoded.micode_metadata.is_none());
        assert_eq!(decoded.messages[0].session_id, "session");
    }

    #[test]
    fn test_micode_envelope_roundtrip_and_take_payload_keep_exact_provenance() {
        let source = write_temp_file(b"{}\n");
        let identity = CacheIdentity::for_client(ClientId::MiMoCode);
        let mut entry = test_entry(identity, source.path(), "session")
            .with_micode_metadata(vec![micode_test_metadata()]);
        let taken = entry.take_payload();
        assert!(entry.messages.is_empty());
        assert!(entry.micode_metadata.is_none());
        assert!(taken.has_valid_micode_metadata());
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("shard.bin");
        write_shard_with_limit(&path, identity, &[taken], MAX_CACHE_SHARD_BYTES).unwrap();
        let envelope: CachedShardEnvelope = bincode::options()
            .deserialize_from(BufReader::new(File::open(&path).unwrap()))
            .unwrap();
        assert_eq!(envelope.format_version, MICODE_CACHE_FORMAT_VERSION);
        match read_shard(&path, identity) {
            ShardReadStatus::Loaded(entries) => {
                assert!(entries[0].has_valid_micode_metadata());
                assert_eq!(
                    entries[0].micode_metadata.as_deref(),
                    Some([micode_test_metadata()].as_slice())
                );
            }
            _ => panic!("unexpected MiMo cache result"),
        }
    }

    /// A shard the previous release wrote for MiMo: envelope version 8, nested
    /// entry in the version-7 layout, because `parent_session_id` postdates
    /// both. Reading it must migrate the messages and keep the provenance
    /// beside them instead of reporting an intact cache as corrupt.
    #[test]
    fn test_released_micode_envelope_migrates_with_its_provenance() {
        let source = write_temp_file(b"{}\n");
        let identity = CacheIdentity::for_client(ClientId::MiMoCode);
        let entry = test_entry(identity, source.path(), "released-mimo");
        let legacy_entry = LegacyCachedSourceEntryV7 {
            parser_namespace: entry.parser_namespace,
            parser_version: entry.parser_version,
            path: entry.path,
            fingerprint: entry.fingerprint,
            messages: entry
                .messages
                .into_iter()
                .map(LegacyUnifiedMessageV7::from)
                .collect(),
            fallback_timestamp_indices: entry.fallback_timestamp_indices,
            codex_incremental: entry.codex_incremental.map(Into::into),
            prime_accounting: entry.prime_accounting,
            opencode_incremental: None,
        };
        let metadata = vec![micode_test_metadata()];
        let envelope = CachedShardEnvelope {
            format_version: LEGACY_MICODE_CACHE_FORMAT_VERSION_V8,
            parser_namespace: identity.namespace.to_string(),
            parser_version: identity.parser_version,
            payload: bincode::options()
                .serialize(&vec![(legacy_entry, Some(metadata.clone()))])
                .unwrap(),
        };
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("released-micode.bin");
        std::fs::write(&path, bincode::options().serialize(&envelope).unwrap()).unwrap();

        assert!(matches!(
            read_shard(&path, identity),
            ShardReadStatus::Migrated(entries)
                if entries.len() == 1
                    && entries[0].messages[0].session_id == "released-mimo"
                    && entries[0].messages[0].parent_session_id.is_none()
                    && entries[0].micode_metadata.as_deref() == Some(metadata.as_slice())
        ));
    }

    #[test]
    #[serial_test::serial]
    fn test_micode_drained_clean_payload_survives_dirty_sibling_shard_save() {
        let cache_home = TempDir::new().unwrap();
        let _env = sandbox_cache_env(cache_home.path());
        let source_home = TempDir::new().unwrap();
        let first = source_home.path().join("first.db");
        std::fs::write(&first, b"first").unwrap();
        let identity = CacheIdentity::for_client(ClientId::MiMoCode);
        let shard = CacheKey::new(identity, &first).shard();
        let second = (0..10000)
            .map(|i| source_home.path().join(format!("sibling-{i}.db")))
            .find(|path| CacheKey::new(identity, path).shard() == shard)
            .unwrap();
        std::fs::write(&second, b"second").unwrap();
        let mut initial = SourceMessageCache::load();
        for (path, id) in [(&first, "first"), (&second, "second")] {
            initial.insert(
                test_entry(identity, path, id).with_micode_metadata(vec![micode_test_metadata()]),
            );
        }
        initial.save_if_dirty();
        let mut next = SourceMessageCache::load();
        let untouched = next.take(identity, &first).unwrap();
        assert!(untouched.has_valid_micode_metadata());
        assert!(next.entry_messages_released(identity, &first));
        std::fs::write(&second, b"second changed").unwrap();
        next.insert(
            test_entry(identity, &second, "changed")
                .with_micode_metadata(vec![micode_test_metadata()]),
        );
        next.save_if_dirty();
        let reloaded = SourceMessageCache::load();
        let first_again = reloaded.take(identity, &first).unwrap();
        let second_again = reloaded.take(identity, &second).unwrap();
        assert!(first_again.has_valid_micode_metadata());
        assert!(second_again.has_valid_micode_metadata());
        assert_eq!(first_again.messages[0].session_id, "first");
        assert_eq!(second_again.messages[0].session_id, "changed");
    }

    #[test]
    fn test_micode_envelope_rejects_wrong_namespace_and_invalid_metadata() {
        let source = write_temp_file(b"{}\n");
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("shard.bin");
        let identity = CacheIdentity::for_client(ClientId::MiMoCode);
        for metadata in [
            vec![],
            vec![crate::sessions::micode::MiMoRowMetadata {
                session_created_bits: Some(f64::NAN.to_bits()),
                ..micode_test_metadata()
            }],
        ] {
            let entry =
                test_entry(identity, source.path(), "session").with_micode_metadata(metadata);
            write_shard_with_limit(&path, identity, &[entry], MAX_CACHE_SHARD_BYTES).unwrap();
            assert!(
                matches!(read_shard(&path,identity),ShardReadStatus::Loaded(entries) if entries[0].micode_metadata.is_none())
            );
        }
        let old_micode_envelope = CachedShardEnvelope {
            format_version: CACHE_FORMAT_VERSION,
            parser_namespace: identity.namespace.to_string(),
            parser_version: identity.parser_version,
            payload: vec![0xff, 0xff],
        };
        std::fs::write(
            &path,
            bincode::options().serialize(&old_micode_envelope).unwrap(),
        )
        .unwrap();
        assert!(matches!(
            read_shard(&path, identity),
            ShardReadStatus::Invalid(_)
        ));

        let unrelated = CacheIdentity::for_client(ClientId::Claude);
        let entry = test_entry(unrelated, source.path(), "retained-claude");
        write_shard_with_limit(&path, unrelated, &[entry], MAX_CACHE_SHARD_BYTES).unwrap();
        let mut envelope: CachedShardEnvelope = bincode::options()
            .deserialize_from(BufReader::new(File::open(&path).unwrap()))
            .unwrap();
        assert_eq!(envelope.format_version, CLAUDE_CACHE_FORMAT_VERSION);
        envelope.format_version = MICODE_CACHE_FORMAT_VERSION;
        std::fs::write(&path, bincode::options().serialize(&envelope).unwrap()).unwrap();
        // Version 12 is also the released Claude checkpoint envelope. A new
        // Claude payload mislabeled as v12 reaches its historical decoder and
        // is invalid, rather than being rejected as a foreign namespace.
        assert!(matches!(
            read_shard(&path, unrelated),
            ShardReadStatus::Invalid(_)
        ));
        let foreign = CacheIdentity::for_client(ClientId::Cursor);
        envelope.parser_namespace = foreign.namespace.to_string();
        envelope.parser_version = foreign.parser_version;
        std::fs::write(&path, bincode::options().serialize(&envelope).unwrap()).unwrap();
        assert!(matches!(read_shard(&path, foreign), ShardReadStatus::Stale));
        envelope.parser_namespace = identity.namespace.to_string();
        envelope.parser_version = identity.parser_version;
        envelope.payload = vec![0xff, 0xff];
        std::fs::write(&path, bincode::options().serialize(&envelope).unwrap()).unwrap();
        assert!(matches!(
            read_shard(&path, identity),
            ShardReadStatus::Invalid(_)
        ));
    }

    #[test]
    fn test_old_micode_v8_layout_migrates_messages_and_row_provenance() {
        let source = write_temp_file(b"{}\n");
        let identity = CacheIdentity::for_client(ClientId::MiMoCode);
        let entry = legacy_v7_entry(test_entry(identity, source.path(), "legacy"));
        let envelope = CachedShardEnvelope {
            format_version: LEGACY_MICODE_CACHE_FORMAT_VERSION_V8,
            parser_namespace: identity.namespace.to_string(),
            parser_version: identity.parser_version,
            payload: bincode::options()
                .serialize(&vec![(entry, Some(vec![micode_test_metadata()]))])
                .unwrap(),
        };
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("legacy.bin");
        std::fs::write(&path, bincode::options().serialize(&envelope).unwrap()).unwrap();
        assert!(matches!(
            read_shard(&path, identity),
            ShardReadStatus::Migrated(entries)
                if entries.len() == 1
                    && entries[0].messages[0].session_id == "legacy"
                    && entries[0].messages[0].service_tier.is_none()
                    && entries[0].has_valid_micode_metadata()
        ));
    }

    #[test]
    fn test_old_micode_v9_layout_migrates_messages_and_row_provenance() {
        let source = write_temp_file(b"{}\n");
        let identity = CacheIdentity::for_client(ClientId::MiMoCode);
        let entry = legacy_v8_entry(test_entry(identity, source.path(), "legacy"));
        let envelope = CachedShardEnvelope {
            format_version: LEGACY_MICODE_CACHE_FORMAT_VERSION_V9,
            parser_namespace: identity.namespace.to_string(),
            parser_version: identity.parser_version,
            payload: bincode::options()
                .serialize(&vec![(entry, Some(vec![micode_test_metadata()]))])
                .unwrap(),
        };
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("legacy.bin");
        std::fs::write(&path, bincode::options().serialize(&envelope).unwrap()).unwrap();
        assert!(matches!(
            read_shard(&path, identity),
            ShardReadStatus::Migrated(entries)
                if entries.len() == 1
                    && entries[0].messages[0].session_id == "legacy"
                    && entries[0].messages[0].tokens.cache_write_1h == 0
                    && entries[0].has_valid_micode_metadata()
        ));
    }

    #[test]
    fn test_old_micode_v10_layout_migrates_messages_and_row_provenance() {
        let source = write_temp_file(b"{}\n");
        let identity = CacheIdentity::for_client(ClientId::MiMoCode);
        let entry = legacy_v9_entry(test_entry(identity, source.path(), "legacy"));
        let envelope = CachedShardEnvelope {
            format_version: LEGACY_MICODE_CACHE_FORMAT_VERSION_V10,
            parser_namespace: identity.namespace.to_string(),
            parser_version: identity.parser_version,
            payload: bincode::options()
                .serialize(&vec![(entry, Some(vec![micode_test_metadata()]))])
                .unwrap(),
        };
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("legacy.bin");
        std::fs::write(&path, bincode::options().serialize(&envelope).unwrap()).unwrap();
        assert!(matches!(
            read_shard(&path, identity),
            ShardReadStatus::Migrated(entries)
                if entries.len() == 1
                    && entries[0].messages[0].session_id == "legacy"
                    && entries[0].messages[0].parent_session_id.is_none()
                    && entries[0].has_valid_micode_metadata()
        ));
    }

    fn run_shard_migration_preserves_claude_compacted_history(
        cache_write: i64,
        cache_write_1h: i64,
        service_tier: Option<&str>,
        format_version: u32,
        rebuild_retention_generation: bool,
        serialize_legacy_entries: impl FnOnce(CachedSourceEntry) -> Vec<u8>,
        assert_version_specific: impl FnOnce(&CachedSourceEntry),
    ) {
        let temp_home = TempDir::new().unwrap();
        let _cache_env = sandbox_cache_env(temp_home.path());
        let source = write_temp_file(b"live transcript no longer contains compacted turn\n");
        let identity = CacheIdentity::for_client(ClientId::Claude);
        let mut entry = test_entry(identity, source.path(), "live-turn");
        let mut retained = UnifiedMessage::new(
            identity.namespace,
            "claude-sonnet-4",
            "anthropic",
            "compacted-turn-only-in-cache",
            2,
            TokenBreakdown {
                input: 11,
                output: 7,
                cache_read: 3,
                cache_write,
                cache_write_1h,
                ..Default::default()
            },
            0.25,
        );
        retained.service_tier = service_tier.map(crate::sessions::SharedStr::from);
        entry.messages.push(retained);
        entry.messages[1].dedup_key = Some("uuid:retained-assistant-turn".to_string());
        entry.fallback_timestamp_indices = vec![1, CLAUDE_RETENTION_PROVENANCE_MARKER];
        let payload = serialize_legacy_entries(entry);
        let key = CacheKey::new(identity, source.path());
        let shard_key = key.shard();
        let shard_path = shard_path(&cache_shard_dir().unwrap(), &shard_key);
        ensure_cache_dir(shard_path.parent().unwrap()).unwrap();
        let envelope = CachedShardEnvelope {
            format_version,
            parser_namespace: identity.namespace.to_string(),
            parser_version: identity.parser_version,
            payload,
        };
        std::fs::write(
            &shard_path,
            bincode::options().serialize(&envelope).unwrap(),
        )
        .unwrap();

        let mut cache = SourceMessageCache::load();
        let migrated = cache.get(identity, source.path()).unwrap();
        assert_eq!(migrated.messages.len(), 2);
        assert_eq!(
            migrated.messages[1].session_id,
            "compacted-turn-only-in-cache"
        );
        assert_eq!(
            migrated.messages[1].dedup_key.as_deref(),
            Some("uuid:retained-assistant-turn")
        );
        assert_version_specific(&migrated);
        if rebuild_retention_generation {
            assert_eq!(migrated.fallback_timestamp_indices, vec![1, usize::MAX]);
            assert!(migrated.needs_retention_provenance_migration());
        } else {
            assert_eq!(
                migrated.fallback_timestamp_indices,
                vec![1, CLAUDE_RETENTION_PROVENANCE_MARKER]
            );
            assert!(!migrated.needs_retention_provenance_migration());
        }
        assert!(cache.has_rewrite_shard(&shard_key));
        cache.save_if_dirty();
        assert!(matches!(
            read_shard(&shard_path, identity),
            ShardReadStatus::Loaded(entries)
                if entries.len() == 1
                    && entries[0].messages.len() == 2
                    && entries[0].messages[1].session_id == "compacted-turn-only-in-cache"
        ));
    }

    #[test]
    #[serial_test::serial]
    fn test_v7_shard_migration_preserves_claude_compacted_history() {
        run_shard_migration_preserves_claude_compacted_history(
            0,
            0,
            None,
            LEGACY_CACHE_FORMAT_VERSION_V7,
            true,
            |entry| {
                bincode::options()
                    .serialize(&vec![legacy_v7_entry(entry)])
                    .unwrap()
            },
            |migrated| {
                assert!(migrated.messages[1].service_tier.is_none());
            },
        );
    }

    #[test]
    #[serial_test::serial]
    fn test_v8_shard_migration_preserves_claude_compacted_history() {
        run_shard_migration_preserves_claude_compacted_history(
            100,
            0,
            Some("priority"),
            LEGACY_CACHE_FORMAT_VERSION_V8,
            true,
            |entry| {
                bincode::options()
                    .serialize(&vec![legacy_v8_entry(entry)])
                    .unwrap()
            },
            |migrated| {
                assert_eq!(
                    migrated.messages[1].service_tier.as_deref(),
                    Some("priority")
                );
                assert_eq!(migrated.messages[1].tokens.cache_write, 100);
                assert_eq!(migrated.messages[1].tokens.cache_write_1h, 0);
            },
        );
    }

    /// Version 9 is the format the previous release wrote: it already carries
    /// the 1-hour split, so its Claude entries migrate with their retention
    /// provenance intact and pay no reparse.
    #[test]
    #[serial_test::serial]
    fn test_v9_shard_migration_keeps_cache_write_1h_and_retention_provenance() {
        run_shard_migration_preserves_claude_compacted_history(
            100,
            25,
            Some("priority"),
            LEGACY_CACHE_FORMAT_VERSION_V9,
            false,
            |entry| {
                bincode::options()
                    .serialize(&vec![legacy_v9_entry(entry)])
                    .unwrap()
            },
            |migrated| {
                assert_eq!(
                    migrated.messages[1].service_tier.as_deref(),
                    Some("priority")
                );
                assert_eq!(migrated.messages[1].tokens.cache_write, 100);
                assert_eq!(migrated.messages[1].tokens.cache_write_1h, 25);
                assert!(migrated.messages[1].parent_session_id.is_none());
            },
        );
    }

    #[test]
    #[serial_test::serial]
    fn test_v6_shard_migration_strips_retention_provenance_marker() {
        run_shard_migration_preserves_claude_compacted_history(
            0,
            0,
            None,
            LEGACY_CACHE_FORMAT_VERSION_V6,
            true,
            |entry| {
                bincode::options()
                    .serialize(&vec![legacy_v6_entry(entry)])
                    .unwrap()
            },
            |migrated| {
                assert!(migrated.messages[1].service_tier.is_none());
            },
        );
    }

    fn run_stale_v8_shard_is_reparsed_with_cache_write_1h(
        client: ClientId,
        scan_client_name: &str,
        stored_parser_version_override: Option<u32>,
        check_cold_entry_provenance: bool,
        reparse_reason: &str,
    ) {
        let temp_home = TempDir::new().unwrap();
        let _cache_env = sandbox_cache_env(temp_home.path());

        let client_dir = PathBuf::from(
            client
                .data()
                .resolve_path_with_env_strategy(&temp_home.path().to_string_lossy(), false),
        )
        .join("myproject");
        std::fs::create_dir_all(&client_dir).unwrap();
        let transcript = client_dir.join("session-1h.jsonl");
        std::fs::write(
            &transcript,
            b"{\"type\":\"assistant\",\"timestamp\":\"2024-12-01T10:00:00.000Z\",\"requestId\":\"req_001\",\"message\":{\"id\":\"msg_001\",\"model\":\"claude-3-5-sonnet\",\"usage\":{\"input_tokens\":10,\"output_tokens\":5,\"cache_creation_input_tokens\":100000,\"cache_creation\":{\"ephemeral_1h_input_tokens\":100000}}}}\n",
        )
        .unwrap();

        let identity = CacheIdentity::for_client(client);
        let scan_client_names = [scan_client_name.to_string()];
        let scan = || {
            crate::parse_all_messages_with_pricing_with_env_strategy(
                &temp_home.path().to_string_lossy(),
                &scan_client_names,
                None,
                false,
                &crate::scanner::ScannerSettings::default(),
            )
        };

        let cold = scan();
        assert_eq!(cold.len(), 1, "the transcript must parse to one message");
        assert_eq!(cold[0].tokens.cache_write_1h, 100000);

        let cache = SourceMessageCache::load();
        let mut entries: Vec<CachedSourceEntry> = cache
            .all_entries()
            .into_iter()
            .filter(|entry| entry.parser_namespace == identity.namespace)
            .collect();
        assert_eq!(entries.len(), 1, "the transcript must be cached");
        let entry = entries.pop().unwrap();
        if check_cold_entry_provenance {
            assert!(
                !entry.needs_retention_provenance_migration(),
                "the cold scan must have written provenance before it is downgraded"
            );
        }
        let legacy_entry = legacy_v8_entry(entry);
        assert_eq!(legacy_entry.messages[0].tokens.cache_write, 100000);

        let key = CacheKey::new(identity, &transcript);
        let shard_key = key.shard();
        let shard_path = shard_path(&cache_shard_dir().unwrap(), &shard_key);
        ensure_cache_dir(shard_path.parent().unwrap()).unwrap();
        let envelope = CachedShardEnvelope {
            format_version: LEGACY_CACHE_FORMAT_VERSION_V8,
            parser_namespace: identity.namespace.to_string(),
            parser_version: stored_parser_version_override.unwrap_or(identity.parser_version),
            payload: bincode::options().serialize(&vec![legacy_entry]).unwrap(),
        };
        std::fs::write(
            &shard_path,
            bincode::options().serialize(&envelope).unwrap(),
        )
        .unwrap();
        drop(cache);

        let warm = scan();
        assert_eq!(warm.len(), 1);
        assert_eq!(warm[0].tokens.cache_write_1h, 100000, "{reparse_reason}");
    }

    #[test]
    #[serial_test::serial]
    fn test_v8_migration_rebuilds_cache_write_1h_from_an_unchanged_live_transcript() {
        run_stale_v8_shard_is_reparsed_with_cache_write_1h(
            ClientId::Claude,
            "claude",
            None,
            true,
            "the legacy V8 entry must be rebuilt from the unchanged live transcript",
        );
    }

    #[test]
    #[serial_test::serial]
    fn test_v8_migration_rebuilds_cherrystudio_cache_write_1h_from_an_unchanged_live_transcript() {
        run_stale_v8_shard_is_reparsed_with_cache_write_1h(
            ClientId::CherryStudio,
            "cherrystudio",
            Some(1),
            false,
            "the stale v1 shard must be reparsed after the parser version bump",
        );
    }

    #[test]
    fn test_legacy_micode_v7_has_no_provenance_and_requires_one_reparse() {
        let source = write_temp_file(b"{}\n");
        let identity = CacheIdentity::for_client(ClientId::MiMoCode);
        let entry = test_entry(identity, source.path(), "legacy");
        // A shard labelled 7 has to hold version-7 bytes: serializing the
        // current layout under a 7 label would only test decoder tolerance for
        // a state no release wrote.
        let legacy_entry = LegacyCachedSourceEntryV7 {
            parser_namespace: entry.parser_namespace,
            parser_version: entry.parser_version,
            path: entry.path,
            fingerprint: entry.fingerprint,
            messages: entry
                .messages
                .into_iter()
                .map(LegacyUnifiedMessageV7::from)
                .collect(),
            fallback_timestamp_indices: entry.fallback_timestamp_indices,
            codex_incremental: entry.codex_incremental.map(Into::into),
            prime_accounting: entry.prime_accounting,
            opencode_incremental: None,
        };
        let envelope = CachedShardEnvelope {
            format_version: LEGACY_CACHE_FORMAT_VERSION_V7,
            parser_namespace: identity.namespace.to_string(),
            parser_version: identity.parser_version,
            payload: bincode::options().serialize(&vec![legacy_entry]).unwrap(),
        };
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("legacy.bin");
        std::fs::write(&path, bincode::options().serialize(&envelope).unwrap()).unwrap();
        assert!(
            matches!(read_shard(&path,identity),ShardReadStatus::Migrated(entries)
            if entries[0].messages.len()==1 && !entries[0].has_valid_micode_metadata())
        );
    }

    #[test]
    fn test_write_shard_round_trips_after_atomic_replace() {
        let source = write_temp_file(b"{}\n");
        let identity = CacheIdentity::for_client(ClientId::Claude);
        let entry = test_entry(identity, source.path(), "session-1");
        let shard_dir = TempDir::new().unwrap();
        let shard_path = shard_dir.path().join("shard.bin");

        write_shard_with_limit(
            &shard_path,
            identity,
            std::slice::from_ref(&entry),
            MAX_CACHE_SHARD_BYTES,
        )
        .unwrap();

        assert!(matches!(
            read_shard(&shard_path, identity),
            ShardReadStatus::Loaded(entries)
                if entries.len() == 1 && entries[0].messages[0].session_id == "session-1"
        ));
    }

    #[cfg(not(windows))]
    #[test]
    fn test_shard_save_batch_overlaps_work_with_a_bounded_lane_count() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::{mpsc, Arc, Condvar};
        use std::time::Duration;

        // A larger enclosing registry must not raise the cache's own in-flight
        // budget. The gate keeps the first jobs resident long enough to measure
        // actual overlap without relying on a sleep.
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(8)
            .build()
            .unwrap();
        let gate = Arc::new((Mutex::new(false), Condvar::new()));
        let active = Arc::new(AtomicUsize::new(0));
        let max_active = Arc::new(AtomicUsize::new(0));
        let (started_tx, started_rx) = mpsc::channel();
        let coordinator_gate = Arc::clone(&gate);
        let coordinator = std::thread::spawn(move || {
            let first = started_rx.recv_timeout(Duration::from_secs(5));
            let second = started_rx.recv_timeout(Duration::from_secs(5));
            let (open, ready) = &*coordinator_gate;
            *open.lock().unwrap() = true;
            ready.notify_all();
            assert!(first.is_ok(), "the first shard never started");
            assert!(second.is_ok(), "the shard batch ran serially");
        });

        let work: Vec<u8> = (0..8).collect();
        let results = pool.install(|| {
            run_shard_save_batch(work.clone(), |item| {
                let current = active.fetch_add(1, Ordering::SeqCst) + 1;
                max_active.fetch_max(current, Ordering::SeqCst);
                let _ = started_tx.send(item);
                let (open, ready) = &*gate;
                let mut open = open.lock().unwrap();
                while !*open {
                    open = ready.wait(open).unwrap();
                }
                drop(open);
                active.fetch_sub(1, Ordering::SeqCst);
                item
            })
        });
        coordinator.join().unwrap();
        assert_eq!(
            results, work,
            "parallel completion must preserve input order"
        );
        assert_eq!(
            max_active.load(Ordering::SeqCst),
            MAX_PARALLEL_SHARD_SAVE_LANES
        );
    }

    #[cfg(windows)]
    #[test]
    fn test_windows_shard_save_batch_stays_serial() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        assert_eq!(MAX_PARALLEL_SHARD_SAVE_LANES, 1);
        let active = AtomicUsize::new(0);
        let max_active = AtomicUsize::new(0);
        let work: Vec<u8> = (0..8).collect();
        let results = run_shard_save_batch(work.clone(), |item| {
            let current = active.fetch_add(1, Ordering::SeqCst) + 1;
            max_active.fetch_max(current, Ordering::SeqCst);
            active.fetch_sub(1, Ordering::SeqCst);
            item
        });

        assert_eq!(results, work);
        assert_eq!(max_active.load(Ordering::SeqCst), 1);
    }

    #[test]
    #[serial_test::serial]
    fn test_source_message_cache_round_trips_across_distinct_shards() {
        let temp_home = TempDir::new().unwrap();
        let _cache_env = sandbox_cache_env(temp_home.path());
        let source_dir = TempDir::new().unwrap();
        let identity = CacheIdentity::for_client(ClientId::Claude);
        let (path_one, path_two) = write_sources_in_distinct_shards(&source_dir, identity);
        let shard_one = cache_shard_path(identity, &path_one);
        let shard_two = cache_shard_path(identity, &path_two);
        assert_ne!(shard_one, shard_two);

        let mut cache = SourceMessageCache::default();
        cache.insert(test_entry(identity, &path_one, "session-1"));
        cache.insert(test_entry(identity, &path_two, "session-2"));
        cache.save_if_dirty();

        assert!(shard_one.is_file());
        assert!(shard_two.is_file());
        let loaded = SourceMessageCache::load();
        assert_eq!(loaded.entry_count(), 2);
        assert!(loaded.get(identity, &path_one).is_some());
        assert!(loaded.get(identity, &path_two).is_some());
    }

    #[test]
    #[serial_test::serial]
    fn test_parallel_save_clears_only_successful_shards() {
        const TEST_SHARD_LIMIT: u64 = 8 * 1024;

        let temp_home = TempDir::new().unwrap();
        let _cache_env = sandbox_cache_env(temp_home.path());
        let source_dir = TempDir::new().unwrap();
        let identity = CacheIdentity::for_client(ClientId::Claude);
        let (small_path, oversized_path) = write_sources_in_distinct_shards(&source_dir, identity);

        let small_key = CacheKey::new(identity, &small_path);
        let oversized_key = CacheKey::new(identity, &oversized_path);
        let small = test_entry(identity, &small_path, "small");
        let mut oversized = test_entry(identity, &oversized_path, "oversized");
        oversized.messages[0].model_id = "x".repeat(TEST_SHARD_LIMIT as usize).into();

        let mut cache = SourceMessageCache::default();
        cache.insert(small);
        cache.insert(oversized);
        cache.save_if_dirty_with_limit(TEST_SHARD_LIMIT);

        assert!(cache_shard_path(identity, &small_path).is_file());
        assert!(!cache_shard_path(identity, &oversized_path).is_file());
        {
            let state = cache.state();
            assert!(!state.dirty_keys.contains(&small_key));
            assert!(state.dirty_keys.contains(&oversized_key));
        }

        cache.insert(test_entry(identity, &oversized_path, "retried"));
        cache.save_if_dirty_with_limit(TEST_SHARD_LIMIT);
        assert!(!cache.is_dirty());
        assert!(matches!(
            read_shard(&cache_shard_path(identity, &oversized_path), identity),
            ShardReadStatus::Loaded(entries)
                if entries.len() == 1 && entries[0].messages[0].session_id == "retried"
        ));
    }

    #[test]
    #[serial_test::serial]
    fn test_aggregate_cache_can_exceed_individual_shard_limit() {
        const TEST_SHARD_LIMIT: u64 = 32 * 1024;

        let temp_home = TempDir::new().unwrap();
        let _cache_env = sandbox_cache_env(temp_home.path());
        let source_dir = TempDir::new().unwrap();
        let identity = CacheIdentity::for_client(ClientId::Claude);
        let (path_one, path_two) = write_sources_in_distinct_shards(&source_dir, identity);

        let mut entry_one = test_entry(identity, &path_one, "session-1");
        entry_one.messages[0].model_id = "a".repeat(20 * 1024).into();
        let mut entry_two = test_entry(identity, &path_two, "session-2");
        entry_two.messages[0].model_id = "b".repeat(20 * 1024).into();

        let mut cache = SourceMessageCache::default();
        cache.insert(entry_one);
        cache.insert(entry_two);
        cache.save_if_dirty_with_limit(TEST_SHARD_LIMIT);
        assert!(
            !cache.is_dirty(),
            "both independently bounded shards should save"
        );

        let shard_one = cache_shard_path(identity, &path_one);
        let shard_two = cache_shard_path(identity, &path_two);
        let size_one = std::fs::metadata(&shard_one).unwrap().len();
        let size_two = std::fs::metadata(&shard_two).unwrap().len();
        assert!(size_one <= TEST_SHARD_LIMIT);
        assert!(size_two <= TEST_SHARD_LIMIT);
        assert!(size_one + size_two > TEST_SHARD_LIMIT);

        let loaded = SourceMessageCache::load();
        assert!(loaded.get(identity, &path_one).is_some());
        assert!(loaded.get(identity, &path_two).is_some());
    }

    #[test]
    #[serial_test::serial]
    fn test_corrupt_shard_does_not_hide_entries_from_other_shards() {
        let temp_home = TempDir::new().unwrap();
        let _cache_env = sandbox_cache_env(temp_home.path());
        let source_dir = TempDir::new().unwrap();
        let identity = CacheIdentity::for_client(ClientId::Claude);
        let (corrupt_path, valid_path) = write_sources_in_distinct_shards(&source_dir, identity);

        let mut cache = SourceMessageCache::default();
        cache.insert(test_entry(identity, &corrupt_path, "corrupt-session"));
        cache.insert(test_entry(identity, &valid_path, "valid-session"));
        cache.save_if_dirty();

        let corrupt_shard = cache_shard_path(identity, &corrupt_path);
        std::fs::write(&corrupt_shard, b"not a bincode shard").unwrap();
        assert!(matches!(
            read_shard(&corrupt_shard, identity),
            ShardReadStatus::Invalid(_)
        ));

        let loaded = SourceMessageCache::load();
        assert!(loaded.get(identity, &corrupt_path).is_none());
        assert_eq!(
            loaded.get(identity, &valid_path).unwrap().messages[0].session_id,
            "valid-session"
        );
        assert!(
            loaded.is_dirty(),
            "the corrupt shard should be scheduled for rewrite"
        );
    }

    #[test]
    #[serial_test::serial]
    fn test_stale_parser_shard_is_skipped_before_decoding_garbage_payload() {
        let temp_home = TempDir::new().unwrap();
        let _cache_env = sandbox_cache_env(temp_home.path());
        let source = write_temp_file(b"claude\n");
        let claude = CacheIdentity::for_client(ClientId::Claude);
        let codex = CacheIdentity::for_client(ClientId::Codex);

        let mut seed = SourceMessageCache::default();
        seed.insert(test_entry(claude, source.path(), "claude-session"));
        seed.save_if_dirty();

        let stale_key = CacheShardKey {
            namespace: codex.namespace.to_string(),
            index: 0,
        };
        let stale_path = shard_path(&cache_shard_dir().unwrap(), &stale_key);
        ensure_cache_dir(stale_path.parent().unwrap()).unwrap();
        let stale_envelope = CachedShardEnvelope {
            format_version: CACHE_FORMAT_VERSION,
            parser_namespace: codex.namespace.to_string(),
            parser_version: codex.parser_version.saturating_sub(1),
            payload: b"deliberately invalid entry payload".to_vec(),
        };
        // Scoped, so the handle is closed before anything rewrites this shard:
        // the rewrite goes through an atomic replace, and Windows refuses to
        // replace a file another handle still has open (`Access is denied`, os
        // error 5). On Unix the rename succeeds with the handle open, which is
        // why the leak was invisible.
        {
            let mut writer = BufWriter::new(File::create(&stale_path).unwrap());
            bincode::options()
                .serialize_into(&mut writer, &stale_envelope)
                .unwrap();
            writer.flush().unwrap();
        }

        assert!(matches!(
            read_shard(&stale_path, codex),
            ShardReadStatus::Stale
        ));
        let mut loaded = SourceMessageCache::load();
        assert_eq!(loaded.entry_count(), 1);
        assert!(loaded.get(claude, source.path()).is_some());
        assert!(loaded.has_rewrite_shard(&stale_key));

        loaded.save_if_dirty();
        assert!(matches!(
            read_shard(&stale_path, codex),
            ShardReadStatus::Loaded(entries) if entries.is_empty()
        ));
        assert!(SourceMessageCache::load()
            .get(claude, source.path())
            .is_some());
    }

    #[test]
    #[serial_test::serial]
    fn test_prior_cache_format_shard_is_skipped_before_decoding_payload() {
        let temp_home = TempDir::new().unwrap();
        let _cache_env = sandbox_cache_env(temp_home.path());
        let codex = CacheIdentity::for_client(ClientId::Codex);
        let stale_key = CacheShardKey {
            namespace: codex.namespace.to_string(),
            index: 0,
        };
        let stale_path = shard_path(&cache_shard_dir().unwrap(), &stale_key);
        ensure_cache_dir(stale_path.parent().unwrap()).unwrap();
        let stale_envelope = CachedShardEnvelope {
            format_version: LEGACY_CACHE_FORMAT_VERSION_V4 - 1,
            parser_namespace: codex.namespace.to_string(),
            parser_version: codex.parser_version,
            payload: b"prior UnifiedMessage layout".to_vec(),
        };
        let mut writer = BufWriter::new(File::create(&stale_path).unwrap());
        bincode::options()
            .serialize_into(&mut writer, &stale_envelope)
            .unwrap();
        writer.flush().unwrap();

        assert!(matches!(
            read_shard(&stale_path, codex),
            ShardReadStatus::Stale
        ));
    }

    #[test]
    #[serial_test::serial]
    fn test_v5_shard_migrates_messages_without_an_incremental_mark() {
        let temp_home = TempDir::new().unwrap();
        let _cache_env = sandbox_cache_env(temp_home.path());
        let source = write_temp_file(b"{}\n");
        let identity = CacheIdentity::for_client(ClientId::OpenCode);
        let entry = test_entry(identity, source.path(), "legacy-opencode");
        let key = CacheKey::from_entry(&entry);
        let shard_key = key.shard();
        let legacy_path = shard_path(&cache_shard_dir().unwrap(), &shard_key);
        ensure_cache_dir(legacy_path.parent().unwrap()).unwrap();
        let legacy_entry = LegacyCachedSourceEntryV5 {
            parser_namespace: entry.parser_namespace,
            parser_version: entry.parser_version,
            path: entry.path,
            fingerprint: entry.fingerprint,
            messages: to_legacy_v7_messages(entry.messages),
            fallback_timestamp_indices: entry.fallback_timestamp_indices,
            codex_incremental: entry.codex_incremental.map(Into::into),
            prime_accounting: entry.prime_accounting,
        };
        let envelope = CachedShardEnvelope {
            format_version: LEGACY_CACHE_FORMAT_VERSION_V5,
            parser_namespace: identity.namespace.to_string(),
            parser_version: identity.parser_version,
            payload: bincode::options().serialize(&vec![legacy_entry]).unwrap(),
        };
        let mut writer = BufWriter::new(File::create(&legacy_path).unwrap());
        bincode::options()
            .serialize_into(&mut writer, &envelope)
            .unwrap();
        writer.flush().unwrap();
        drop(writer);

        // An entry written before the mark existed keeps its messages and
        // takes one full parse to acquire one, rather than being discarded.
        assert!(matches!(
            read_shard(&legacy_path, identity),
            ShardReadStatus::Migrated(entries)
                if entries.len() == 1
                    && entries[0].messages[0].session_id == "legacy-opencode"
                    && entries[0].opencode_incremental.is_none()
        ));

        let mut cache = SourceMessageCache::load();
        assert_eq!(
            cache.get(identity, source.path()).unwrap().messages[0].session_id,
            "legacy-opencode"
        );
        assert!(cache.has_rewrite_shard(&shard_key));
        cache.save_if_dirty();
        assert!(matches!(
            read_shard(&legacy_path, identity),
            ShardReadStatus::Loaded(entries) if entries.len() == 1
        ));
    }

    #[test]
    #[serial_test::serial]
    fn test_v6_shard_migrates_messages_and_rebuilds_row_provenance() {
        let temp_home = TempDir::new().unwrap();
        let _cache_env = sandbox_cache_env(temp_home.path());
        let source = write_temp_file(b"{}\n");
        let identity = CacheIdentity::for_client(ClientId::OpenCode);
        let entry = test_entry(identity, source.path(), "v6-opencode");
        let key = CacheKey::from_entry(&entry);
        let shard_key = key.shard();
        let legacy_path = shard_path(&cache_shard_dir().unwrap(), &shard_key);
        ensure_cache_dir(legacy_path.parent().unwrap()).unwrap();
        let legacy_entry = LegacyCachedSourceEntryV6 {
            parser_namespace: entry.parser_namespace,
            parser_version: entry.parser_version,
            path: entry.path,
            fingerprint: entry.fingerprint,
            messages: to_legacy_v7_messages(entry.messages),
            fallback_timestamp_indices: entry.fallback_timestamp_indices,
            codex_incremental: entry.codex_incremental.map(Into::into),
            prime_accounting: entry.prime_accounting,
            opencode_incremental: Some(LegacyOpenCodeIncrementalStateV6 {
                groups: vec![Some(LegacyOpenCodeGroupMarkV6 {
                    query_digest: 7,
                    row_count: 1,
                    created_high_water: 10,
                    updated_high_water: 20,
                    metadata_high_water: 30,
                })],
                merged_dedup_keys: vec!["old-key".to_string()],
            }),
        };
        let envelope = CachedShardEnvelope {
            format_version: LEGACY_CACHE_FORMAT_VERSION_V6,
            parser_namespace: identity.namespace.to_string(),
            parser_version: identity.parser_version,
            payload: bincode::options().serialize(&vec![legacy_entry]).unwrap(),
        };
        let mut writer = BufWriter::new(File::create(&legacy_path).unwrap());
        bincode::options()
            .serialize_into(&mut writer, &envelope)
            .unwrap();
        writer.flush().unwrap();
        drop(writer);

        assert!(matches!(
            read_shard(&legacy_path, identity),
            ShardReadStatus::Migrated(entries)
                if entries.len() == 1
                    && entries[0].messages[0].session_id == "v6-opencode"
                    && entries[0].opencode_incremental.is_none()
        ));

        let mut cache = SourceMessageCache::load();
        let migrated = cache.get(identity, source.path()).unwrap();
        assert_eq!(migrated.messages[0].session_id, "v6-opencode");
        assert!(migrated.opencode_incremental.is_none());
        assert!(cache.has_rewrite_shard(&shard_key));
        cache.save_if_dirty();
        assert!(matches!(
            read_shard(&legacy_path, identity),
            ShardReadStatus::Loaded(entries) if entries.len() == 1
        ));
    }

    #[test]
    #[serial_test::serial]
    fn test_v7_shard_migrates_messages_without_the_parent_link() {
        let temp_home = TempDir::new().unwrap();
        let _cache_env = sandbox_cache_env(temp_home.path());
        let source = write_temp_file(b"{}\n");
        let identity = CacheIdentity::for_client(ClientId::Claude);
        let entry = test_entry(identity, source.path(), "v7-claude");
        let key = CacheKey::from_entry(&entry);
        let shard_key = key.shard();
        let legacy_path = shard_path(&cache_shard_dir().unwrap(), &shard_key);
        ensure_cache_dir(legacy_path.parent().unwrap()).unwrap();
        let legacy_entry = LegacyCachedSourceEntryV7 {
            parser_namespace: entry.parser_namespace,
            parser_version: entry.parser_version,
            path: entry.path,
            fingerprint: entry.fingerprint,
            messages: entry
                .messages
                .into_iter()
                .map(LegacyUnifiedMessageV7::from)
                .collect(),
            fallback_timestamp_indices: entry.fallback_timestamp_indices,
            codex_incremental: entry.codex_incremental.map(Into::into),
            prime_accounting: entry.prime_accounting,
            opencode_incremental: None,
        };
        let envelope = CachedShardEnvelope {
            format_version: LEGACY_CACHE_FORMAT_VERSION_V7,
            parser_namespace: identity.namespace.to_string(),
            parser_version: identity.parser_version,
            payload: bincode::options().serialize(&vec![legacy_entry]).unwrap(),
        };
        let mut writer = BufWriter::new(File::create(&legacy_path).unwrap());
        bincode::options()
            .serialize_into(&mut writer, &envelope)
            .unwrap();
        writer.flush().unwrap();
        drop(writer);

        // given: a shard from the release before UnifiedMessage gained the
        // parent link, when: it is read under the current identity, then: its
        // messages migrate with the link empty instead of being discarded.
        assert!(matches!(
            read_shard(&legacy_path, identity),
            ShardReadStatus::Migrated(entries)
                if entries.len() == 1
                    && entries[0].messages[0].session_id == "v7-claude"
                    && entries[0].messages[0].parent_session_id.is_none()
        ));

        let mut cache = SourceMessageCache::load();
        let migrated = cache.get(identity, source.path()).unwrap();
        assert_eq!(migrated.messages[0].session_id, "v7-claude");
        assert!(migrated.messages[0].parent_session_id.is_none());
        assert!(cache.has_rewrite_shard(&shard_key));
        cache.save_if_dirty();
        assert!(matches!(
            read_shard(&legacy_path, identity),
            ShardReadStatus::Loaded(entries) if entries.len() == 1
        ));
    }

    #[test]
    #[serial_test::serial]
    fn test_v4_shard_migrates_messages_and_rewrites_once() {
        let temp_home = TempDir::new().unwrap();
        let _cache_env = sandbox_cache_env(temp_home.path());
        let source = write_temp_file(b"{}\n");
        let identity = CacheIdentity::for_client(ClientId::PrimeAgent);
        let entry = test_entry(identity, source.path(), "legacy-prime");
        let key = CacheKey::from_entry(&entry);
        let shard_key = key.shard();
        let legacy_path = shard_path(&cache_shard_dir().unwrap(), &shard_key);
        ensure_cache_dir(legacy_path.parent().unwrap()).unwrap();
        let legacy_entry = LegacyCachedSourceEntryV4 {
            parser_namespace: entry.parser_namespace,
            parser_version: entry.parser_version,
            path: entry.path,
            fingerprint: entry.fingerprint,
            messages: to_legacy_v7_messages(entry.messages),
            fallback_timestamp_indices: entry.fallback_timestamp_indices,
            codex_incremental: entry.codex_incremental.map(Into::into),
        };
        let envelope = CachedShardEnvelope {
            format_version: LEGACY_CACHE_FORMAT_VERSION_V4,
            parser_namespace: identity.namespace.to_string(),
            parser_version: identity.parser_version,
            payload: bincode::options().serialize(&vec![legacy_entry]).unwrap(),
        };
        let mut writer = BufWriter::new(File::create(&legacy_path).unwrap());
        bincode::options()
            .serialize_into(&mut writer, &envelope)
            .unwrap();
        writer.flush().unwrap();
        drop(writer);

        assert!(matches!(
            read_shard(&legacy_path, identity),
            ShardReadStatus::Migrated(entries)
                if entries.len() == 1
                    && entries[0].messages[0].session_id == "legacy-prime"
                    && entries[0].prime_accounting.is_none()
        ));

        let mut cache = SourceMessageCache::load();
        assert_eq!(
            cache.get(identity, source.path()).unwrap().messages[0].session_id,
            "legacy-prime"
        );
        assert!(cache.has_rewrite_shard(&shard_key));
        cache.save_if_dirty();
        assert!(matches!(
            read_shard(&legacy_path, identity),
            ShardReadStatus::Loaded(entries)
                if entries.len() == 1 && entries[0].prime_accounting.is_none()
        ));
    }

    /// A shard whose envelope is intact but whose payload no longer decodes is
    /// `Invalid`, not a migration that quietly produced nothing. The
    /// released-binary gate failed the job on the decoder's stderr warning for
    /// the same reason: a legacy branch that stops decoding has to discard
    /// loudly rather than report an empty cache as a successful read.
    ///
    /// This is the branch the parser-identity check hides. `read_shard_with_limit`
    /// compares the identity before it looks at the format, so a predecessor's
    /// shard is already `Stale` and never reaches a decoder -- only a shard
    /// written under the running identity with an older `CACHE_FORMAT_VERSION`
    /// does.
    #[test]
    #[serial_test::serial]
    fn a_legacy_format_shard_whose_payload_will_not_decode_is_invalid() {
        let temp_home = TempDir::new().unwrap();
        let _cache_env = sandbox_cache_env(temp_home.path());
        let identity = CacheIdentity::for_client(ClientId::Dsh);
        let key = CacheShardKey {
            namespace: identity.namespace.to_string(),
            index: 0,
        };
        let path = shard_path(&cache_shard_dir().unwrap(), &key);
        ensure_cache_dir(path.parent().unwrap()).unwrap();
        let envelope = CachedShardEnvelope {
            format_version: LEGACY_CACHE_FORMAT_VERSION_V6,
            parser_namespace: identity.namespace.to_string(),
            parser_version: identity.parser_version,
            payload: b"an entry layout that does not deserialize".to_vec(),
        };
        {
            let mut writer = BufWriter::new(File::create(&path).unwrap());
            bincode::options()
                .serialize_into(&mut writer, &envelope)
                .unwrap();
            writer.flush().unwrap();
        }

        assert!(matches!(
            read_shard(&path, identity),
            ShardReadStatus::Invalid(_)
        ));
    }

    #[test]
    #[serial_test::serial]
    fn test_copilot_stale_cache_is_rejected_and_rebuilt_with_root_agent() {
        let temp_home = TempDir::new().unwrap();
        let _cache_env = sandbox_cache_env(temp_home.path());
        let source_dir = TempDir::new().unwrap();
        let source_path = source_dir.path().join("copilot-otel.jsonl");
        std::fs::write(
            &source_path,
            concat!(
                r#"{"type":"span","traceId":"trace-cache","spanId":"invoke-sub","parentSpanId":"tool-task","name":"invoke_agent","attributes":{"gen_ai.operation.name":"invoke_agent","gen_ai.agent.id":"github.copilot.subagent"}}"#,
                "\n",
                r#"{"type":"span","traceId":"trace-cache","spanId":"tool-task","parentSpanId":"invoke-root","name":"execute_tool task"}"#,
                "\n",
                r#"{"type":"span","traceId":"trace-cache","spanId":"invoke-root","name":"invoke_agent","attributes":{"gen_ai.operation.name":"invoke_agent","gen_ai.agent.id":"github.copilot.default"}}"#,
                "\n",
                r#"{"type":"span","traceId":"trace-cache","spanId":"chat","parentSpanId":"invoke-root","name":"chat gpt-5.4-mini","attributes":{"gen_ai.operation.name":"chat","gen_ai.request.model":"gpt-5.4-mini","gen_ai.response.model":"gpt-5.4-mini","gen_ai.usage.input_tokens":1,"gen_ai.usage.output_tokens":1}}"#,
                "\n",
                r#"{"type":"span","traceId":"trace-cache","spanId":"chat","parentSpanId":"invoke-root","name":"chat gpt-5.4-mini","attributes":{"gen_ai.operation.name":"chat","gen_ai.request.model":"gpt-5.4-mini","gen_ai.response.model":"gpt-5.4-mini","gen_ai.usage.input_tokens":9,"gen_ai.usage.output_tokens":8}}"#,
                "\n",
            ),
        )
        .unwrap();

        let current_identity = CacheIdentity::for_client(ClientId::Copilot);
        let stale_identity = CacheIdentity {
            namespace: current_identity.namespace,
            parser_version: current_identity.parser_version.saturating_sub(1),
        };
        let mut stale_message = UnifiedMessage::new_with_dedup(
            "copilot",
            "gpt-5.4-mini",
            "github-copilot",
            "trace-cache",
            1,
            TokenBreakdown {
                input: 1,
                output: 1,
                cache_read: 0,
                cache_write: 0,
                cache_write_1h: 0,
                reasoning: 0,
            },
            0.0,
            Some("trace-cache:chat".to_string()),
        );
        stale_message.agent = Some("github.copilot.subagent".to_string().into());
        let stale_duplicate = UnifiedMessage::new_with_dedup(
            "copilot",
            "gpt-5.4-mini",
            "github-copilot",
            "trace-cache",
            2,
            TokenBreakdown {
                input: 9,
                output: 8,
                cache_read: 0,
                cache_write: 0,
                cache_write_1h: 0,
                reasoning: 0,
            },
            0.0,
            Some("trace-cache:chat".to_string()),
        );
        let fingerprint = SourceFingerprint::from_path(&source_path).unwrap();
        let stale_entry = CachedSourceEntry::new(
            stale_identity,
            &source_path,
            fingerprint.clone(),
            vec![stale_message, stale_duplicate],
            Vec::new(),
            None,
        );
        let shard_key = CacheKey::new(current_identity, &source_path).shard();
        let stale_path = shard_path(&cache_shard_dir().unwrap(), &shard_key);
        ensure_cache_dir(stale_path.parent().unwrap()).unwrap();
        write_shard_with_limit(
            &stale_path,
            stale_identity,
            &[stale_entry],
            MAX_CACHE_SHARD_BYTES,
        )
        .unwrap();

        let mut loaded = SourceMessageCache::load();
        assert!(
            loaded.get(current_identity, &source_path).is_none(),
            "a stale Copilot cache entry must not be served after the parser output change"
        );
        assert!(loaded.has_rewrite_shard(&shard_key));
        assert_eq!(
            SourceFingerprint::from_path(&source_path).unwrap(),
            fingerprint,
            "the source fingerprint must remain unchanged; parser version causes invalidation"
        );

        let rebuilt = crate::sessions::copilot::parse_copilot_file(&source_path);
        assert_eq!(rebuilt.len(), 1);
        assert_eq!(rebuilt[0].dedup_key.as_deref(), Some("trace-cache:chat"));
        assert_eq!(rebuilt[0].tokens.input, 9);
        assert_eq!(rebuilt[0].tokens.output, 8);
        assert_eq!(
            rebuilt[0].agent.as_deref(),
            Some("github.copilot.default"),
            "a cold rebuild must use the root invoke_agent attribution"
        );
        loaded.insert(CachedSourceEntry::new(
            current_identity,
            &source_path,
            fingerprint,
            rebuilt,
            Vec::new(),
            None,
        ));
        loaded.save_if_dirty();

        let reloaded = SourceMessageCache::load();
        let cached = reloaded
            .get(current_identity, &source_path)
            .expect("rebuilt Copilot cache entry should survive reload");
        assert_eq!(cached.parser_version, current_identity.parser_version);
        assert_eq!(
            cached.messages[0].agent.as_deref(),
            Some("github.copilot.default")
        );
        assert!(matches!(
            read_shard(&stale_path, current_identity),
            ShardReadStatus::Loaded(entries)
                if entries.len() == 1
                    && entries[0].messages[0].tokens.input == 9
                    && entries[0].messages[0].agent.as_deref()
                        == Some("github.copilot.default")
        ));
    }

    /// #1100: a scan must not deserialize namespaces it never reads.
    ///
    /// Before this was lazy, `load` read every shard of every client up front,
    /// so a one-file `-c droid` scan paid for the whole machine's history —
    /// 1.16 GB against a 358 MB cache on the reporter's class of machine — and
    /// the TUI paid it again on every auto-refresh.
    #[test]
    #[serial_test::serial]
    fn load_reads_only_the_namespaces_a_scan_touches() {
        let temp_home = TempDir::new().unwrap();
        let _cache_env = sandbox_cache_env(temp_home.path());
        let claude = CacheIdentity::for_client(ClientId::Claude);
        let codex = CacheIdentity::for_client(ClientId::Codex);
        let claude_source = write_temp_file(b"claude\n");
        let codex_source = write_temp_file(b"codex\n");

        let mut seed = SourceMessageCache::default();
        seed.insert(test_entry(claude, claude_source.path(), "claude-session"));
        seed.insert(test_entry(codex, codex_source.path(), "codex-session"));
        seed.save_if_dirty();

        let cache = SourceMessageCache::load();
        assert_eq!(
            cache.loaded_namespace_count(),
            0,
            "opening the cache must not read a single shard"
        );

        assert!(cache.take(codex, codex_source.path()).is_some());
        assert_eq!(
            cache.loaded_namespace_count(),
            1,
            "only the namespace that was asked for may be deserialized"
        );
        assert!(
            !cache.namespace_is_loaded(claude.namespace),
            "an untouched client's history must stay on disk"
        );
    }

    /// #1100: the payload handed to a scan must leave the cache, not be copied
    /// out of it. Holding both made a run cost the whole cache plus its own
    /// output at the same time.
    #[test]
    #[serial_test::serial]
    fn take_releases_the_entry_payload_but_keeps_its_metadata() {
        let temp_home = TempDir::new().unwrap();
        let _cache_env = sandbox_cache_env(temp_home.path());
        let identity = CacheIdentity::for_client(ClientId::Codex);
        let source = write_temp_file(b"codex\n");

        let mut seed = SourceMessageCache::default();
        seed.insert(test_entry(identity, source.path(), "codex-session"));
        seed.save_if_dirty();

        let cache = SourceMessageCache::load();
        let taken = cache.take(identity, source.path()).expect("warm entry");
        assert_eq!(taken.messages.len(), 1);
        assert_eq!(taken.messages[0].session_id, "codex-session");

        assert!(
            cache.entry_messages_released(identity, source.path()),
            "the cache must not keep a second copy of a payload it handed out"
        );
        assert_eq!(
            cache.entry_fingerprint(identity, source.path()),
            Some(taken.fingerprint.clone()),
            "the husk still has to answer fingerprint and invalidation lookups"
        );
    }

    /// A drained clean entry is still on disk, so a shard rewrite driven by a
    /// different file must carry it forward untouched. If `save_if_dirty` ever
    /// starts writing shards from memory alone, this is the test that fails.
    #[test]
    #[serial_test::serial]
    fn saving_after_a_take_keeps_the_drained_entry_on_disk() {
        let temp_home = TempDir::new().unwrap();
        let _cache_env = sandbox_cache_env(temp_home.path());
        let identity = CacheIdentity::for_client(ClientId::Codex);
        let untouched = write_temp_file(b"untouched\n");
        let rewritten = write_temp_file(b"rewritten\n");

        let mut seed = SourceMessageCache::default();
        seed.insert(test_entry(identity, untouched.path(), "kept-session"));
        seed.save_if_dirty();

        let mut cache = SourceMessageCache::load();
        assert!(cache.take(identity, untouched.path()).is_some());
        cache.insert(test_entry(identity, rewritten.path(), "new-session"));
        cache.save_if_dirty();

        let reloaded = SourceMessageCache::load();
        assert_eq!(
            reloaded
                .get(identity, untouched.path())
                .expect("the drained entry must survive the save")
                .messages[0]
                .session_id,
            "kept-session"
        );
        assert_eq!(
            reloaded
                .get(identity, rewritten.path())
                .expect("the newly cached entry must be saved")
                .messages[0]
                .session_id,
            "new-session"
        );
    }

    /// A Claude entry holds turns the live transcript no longer contains, and
    /// the cache is the only copy (#994). Draining one would make a second
    /// lookup look like a cold source and retire that history for good, so an
    /// entry that is carrying retained rows is served by clone instead.
    #[test]
    #[serial_test::serial]
    fn take_keeps_the_payload_of_an_entry_carrying_retained_history() {
        let temp_home = TempDir::new().unwrap();
        let _cache_env = sandbox_cache_env(temp_home.path());
        let identity = CacheIdentity::for_client(ClientId::Claude);
        let source = write_temp_file(b"claude\n");

        let live = keyed_message(identity.namespace, "claude-session", "live:req_live");
        let retained = keyed_message(identity.namespace, "claude-session", "old:req_old");
        let mut seed = SourceMessageCache::default();
        seed.insert(CachedSourceEntry::new_with_retained_message_keys(
            identity,
            source.path(),
            SourceFingerprint::from_path(source.path()).unwrap(),
            vec![live, retained],
            &HashSet::from(["old:req_old".to_string()]),
        ));
        seed.save_if_dirty();

        let cache = SourceMessageCache::load();
        let first = cache.take(identity, source.path()).expect("warm entry");
        assert_eq!(first.messages.len(), 2);
        assert_eq!(
            cache
                .take(identity, source.path())
                .expect("a retained-history entry must survive being read")
                .messages
                .len(),
            2,
            "the only copy of a compacted turn must not leave the cache"
        );
    }

    /// The same namespace, but nothing was retained: the live file reproduces
    /// every row, so the entry drains like any other and Claude-heavy machines
    /// still get the memory back.
    #[test]
    #[serial_test::serial]
    fn take_drains_a_claude_entry_with_no_retained_history() {
        let temp_home = TempDir::new().unwrap();
        let _cache_env = sandbox_cache_env(temp_home.path());
        let identity = CacheIdentity::for_client(ClientId::Claude);
        let source = write_temp_file(b"claude\n");

        let live = keyed_message(identity.namespace, "claude-session", "live:req_live");
        let mut seed = SourceMessageCache::default();
        seed.insert(CachedSourceEntry::new_with_retained_message_keys(
            identity,
            source.path(),
            SourceFingerprint::from_path(source.path()).unwrap(),
            vec![live],
            &HashSet::new(),
        ));
        seed.save_if_dirty();

        let cache = SourceMessageCache::load();
        assert_eq!(
            cache
                .take(identity, source.path())
                .expect("warm entry")
                .messages
                .len(),
            1
        );
        assert!(
            cache.entry_messages_released(identity, source.path()),
            "an entry with an empty retained set is reproducible from the live \
             file, so it must not keep a second copy"
        );
    }

    /// An entry written before retention provenance existed cannot say which of
    /// its rows the live file already dropped, so it has to be treated as
    /// carrying history even though its retained set reads as empty.
    #[test]
    #[serial_test::serial]
    fn take_keeps_the_payload_of_a_pre_provenance_claude_entry() {
        let temp_home = TempDir::new().unwrap();
        let _cache_env = sandbox_cache_env(temp_home.path());
        let identity = CacheIdentity::for_client(ClientId::Claude);
        let source = write_temp_file(b"claude\n");

        let mut seed = SourceMessageCache::default();
        // `test_entry` builds the legacy shape: messages, no provenance marker.
        let legacy = test_entry(identity, source.path(), "claude-session");
        assert!(legacy.needs_retention_provenance_migration());
        seed.insert(legacy);
        seed.save_if_dirty();

        let cache = SourceMessageCache::load();
        assert!(cache.take(identity, source.path()).is_some());
        assert!(
            !cache.entry_messages_released(identity, source.path()),
            "a legacy entry may be hiding retained rows it cannot identify"
        );
    }

    /// Invalidating a source the current process never read still has to
    /// record the fingerprint it replaces, so the stale shard row is dropped.
    #[test]
    #[serial_test::serial]
    fn remove_loads_the_namespace_it_invalidates() {
        let temp_home = TempDir::new().unwrap();
        let _cache_env = sandbox_cache_env(temp_home.path());
        let identity = CacheIdentity::for_client(ClientId::Codex);
        let source = write_temp_file(b"codex\n");

        let mut seed = SourceMessageCache::default();
        seed.insert(test_entry(identity, source.path(), "codex-session"));
        seed.save_if_dirty();

        let mut cache = SourceMessageCache::load();
        cache.remove(identity, source.path());
        cache.save_if_dirty();

        assert!(SourceMessageCache::load()
            .get(identity, source.path())
            .is_none());
    }

    /// A source that vanished is dropped as its namespace loads, which is the
    /// only pruning pass left now that nothing reads the whole cache.
    #[test]
    #[serial_test::serial]
    fn loading_a_namespace_prunes_entries_whose_source_is_gone() {
        let temp_home = TempDir::new().unwrap();
        let _cache_env = sandbox_cache_env(temp_home.path());
        let identity = CacheIdentity::for_client(ClientId::Codex);
        let source = write_temp_file(b"codex\n");
        let path = source.path().to_path_buf();

        let mut seed = SourceMessageCache::default();
        seed.insert(test_entry(identity, &path, "codex-session"));
        seed.save_if_dirty();
        drop(source);
        assert!(!path.exists());

        let mut cache = SourceMessageCache::load();
        assert!(cache.take(identity, &path).is_none());
        cache.save_if_dirty();

        assert!(SourceMessageCache::load().get(identity, &path).is_none());
    }

    /// The shard on disk is older than what this scan produced, so loading the
    /// namespace afterwards must not resurrect the stale row.
    #[test]
    #[serial_test::serial]
    fn a_lazy_namespace_load_does_not_overwrite_this_scan_s_entries() {
        let temp_home = TempDir::new().unwrap();
        let _cache_env = sandbox_cache_env(temp_home.path());
        let identity = CacheIdentity::for_client(ClientId::Codex);
        let source = write_temp_file(b"codex\n");

        let mut seed = SourceMessageCache::default();
        seed.insert(test_entry(identity, source.path(), "stale-session"));
        seed.save_if_dirty();

        let mut cache = SourceMessageCache::load();
        cache.insert(test_entry(identity, source.path(), "fresh-session"));
        assert_eq!(
            cache
                .get(identity, source.path())
                .expect("the freshly inserted entry")
                .messages[0]
                .session_id,
            "fresh-session",
            "a later shard read must not clobber what this scan just produced"
        );
    }

    #[test]
    #[serial_test::serial]
    fn test_explicit_invalidation_of_existing_path_persists() {
        let temp_home = TempDir::new().unwrap();
        let _cache_env = sandbox_cache_env(temp_home.path());
        let source = write_temp_file(b"still exists\n");
        let identity = CacheIdentity::for_client(ClientId::Claude);

        let mut seed = SourceMessageCache::default();
        seed.insert(test_entry(identity, source.path(), "session-1"));
        seed.save_if_dirty();
        assert!(SourceMessageCache::load()
            .get(identity, source.path())
            .is_some());

        let mut cache = SourceMessageCache::load();
        cache.remove(identity, source.path());
        cache.save_if_dirty();

        assert!(
            source.path().is_file(),
            "invalidation must not remove the source"
        );
        assert!(SourceMessageCache::load()
            .get(identity, source.path())
            .is_none());
    }

    #[test]
    #[serial_test::serial]
    fn test_stale_invalidation_preserves_concurrently_refreshed_entry() {
        let temp_home = TempDir::new().unwrap();
        let _cache_env = sandbox_cache_env(temp_home.path());
        let source_dir = TempDir::new().unwrap();
        let path = source_dir.path().join("session.jsonl");
        let identity = CacheIdentity::for_client(ClientId::Claude);
        std::fs::write(&path, b"old\n").unwrap();

        let mut seed = SourceMessageCache::default();
        seed.insert(test_entry(identity, &path, "old-session"));
        seed.save_if_dirty();

        let mut stale_invalidator = SourceMessageCache::load();
        stale_invalidator.remove(identity, &path);

        std::fs::write(&path, b"fresh-content\n").unwrap();
        let mut fresh_writer = SourceMessageCache::load();
        fresh_writer.insert(test_entry(identity, &path, "fresh-session"));
        fresh_writer.save_if_dirty();

        stale_invalidator.save_if_dirty();

        let loaded = SourceMessageCache::load();
        assert_eq!(
            loaded.get(identity, &path).unwrap().messages[0].session_id,
            "fresh-session"
        );
    }

    #[test]
    fn test_prune_missing_files_removes_deleted_entries() {
        let file = write_temp_file(b"{}\n");
        let path = file.path().to_path_buf();
        let identity = CacheIdentity::for_client(ClientId::Claude);

        let mut cache = SourceMessageCache::default();
        cache.insert(test_entry(identity, &path, "session-1"));

        std::fs::remove_file(&path).unwrap();
        cache.prune_missing_files();

        assert!(cache.all_entries().is_empty());
    }

    #[test]
    #[serial_test::serial]
    fn test_fallback_cache_dir_prefers_runtime_dir() {
        let runtime_dir = TempDir::new().unwrap();
        let original_xdg_runtime_dir = std::env::var("XDG_RUNTIME_DIR").ok();
        restore_env_var("XDG_RUNTIME_DIR", Some(runtime_dir.path()));

        {
            assert_eq!(
                fallback_cache_dir(),
                Some(runtime_dir.path().join("tokscale"))
            );
        }

        restore_env_var("XDG_RUNTIME_DIR", original_xdg_runtime_dir);
    }

    #[test]
    #[serial_test::serial]
    fn test_save_if_dirty_marks_cache_clean() {
        let temp_home = TempDir::new().unwrap();
        let _cache_env = sandbox_cache_env(temp_home.path());

        let mut cache = SourceMessageCache::default();
        assert!(!cache.is_dirty());

        {
            let file = write_temp_file(b"{}\n");
            let identity = CacheIdentity::for_client(ClientId::Claude);
            cache.insert(test_entry(identity, file.path(), "session-1"));
            assert!(cache.is_dirty());

            cache.save_if_dirty();
            assert!(!cache.is_dirty());
        }
    }

    #[test]
    #[serial_test::serial]
    fn test_save_if_dirty_merges_concurrent_writers() {
        let temp_home = TempDir::new().unwrap();
        let _cache_env = sandbox_cache_env(temp_home.path());

        {
            let source_dir = TempDir::new().unwrap();
            let identity = CacheIdentity::for_client(ClientId::Claude);
            let (path_one, path_two) = write_sources_in_same_shard(&source_dir, identity);
            assert_eq!(
                CacheKey::new(identity, &path_one).shard(),
                CacheKey::new(identity, &path_two).shard()
            );

            let mut writer_one = SourceMessageCache::load();
            let mut writer_two = SourceMessageCache::load();

            writer_one.insert(test_entry(identity, &path_one, "session-1"));
            writer_two.insert(test_entry(identity, &path_two, "session-2"));

            writer_one.save_if_dirty();
            writer_two.save_if_dirty();

            let loaded = SourceMessageCache::load();
            assert!(loaded.get(identity, &path_one).is_some());
            assert!(loaded.get(identity, &path_two).is_some());
        }
    }

    #[test]
    #[serial_test::serial]
    fn test_save_if_dirty_preserves_recreated_path_from_concurrent_writer() {
        let temp_home = TempDir::new().unwrap();
        let _cache_env = sandbox_cache_env(temp_home.path());

        {
            let source_dir = TempDir::new().unwrap();
            let path = source_dir.path().join("session.jsonl");
            std::fs::write(&path, b"{\"id\":\"old\"}\n").unwrap();
            let identity = CacheIdentity::for_client(ClientId::Claude);

            let mut seed = SourceMessageCache::default();
            seed.insert(test_entry(identity, &path, "old-session"));
            seed.save_if_dirty();

            let mut stale_deleter = SourceMessageCache::load();
            std::fs::remove_file(&path).unwrap();
            stale_deleter.prune_missing_files();

            std::fs::write(&path, b"{\"id\":\"fresh\"}\n").unwrap();
            let mut fresh_writer = SourceMessageCache::load();
            fresh_writer.insert(test_entry(identity, &path, "fresh-session"));
            fresh_writer.save_if_dirty();

            stale_deleter.save_if_dirty();

            let loaded = SourceMessageCache::load();
            let entry = loaded
                .get(identity, &path)
                .expect("recreated source cache entry should survive stale delete");
            assert_eq!(entry.messages[0].session_id, "fresh-session");
        }
    }

    fn keyed_message(namespace: &str, session_id: &str, dedup_key: &str) -> UnifiedMessage {
        UnifiedMessage::new_with_dedup(
            namespace,
            "claude-3-5-sonnet",
            "anthropic",
            session_id,
            1,
            TokenBreakdown {
                input: 1,
                output: 2,
                cache_read: 0,
                cache_write: 0,
                cache_write_1h: 0,
                reasoning: 0,
            },
            0.0,
            Some(dedup_key.to_string()),
        )
    }

    fn entry_with_messages(
        identity: CacheIdentity,
        path: &Path,
        messages: Vec<UnifiedMessage>,
    ) -> CachedSourceEntry {
        CachedSourceEntry::new(
            identity,
            path,
            SourceFingerprint::from_path(path).unwrap(),
            messages,
            Vec::new(),
            None,
        )
    }

    fn cancellation_entry(
        identity: CacheIdentity,
        path: &Path,
        label: usize,
        live_input: i64,
        include_retained: bool,
    ) -> CachedSourceEntry {
        let live_key = format!("msg_live_{label}:req_live_{label}");
        let retained_key = format!("msg_retained_{label}:req_retained_{label}");
        let mut live = keyed_message(identity.namespace, &format!("session-{label}"), &live_key);
        live.tokens.input = live_input;
        let mut messages = vec![live];
        let retained_keys = if include_retained {
            messages.push(keyed_message(
                identity.namespace,
                &format!("session-{label}"),
                &retained_key,
            ));
            HashSet::from([retained_key])
        } else {
            HashSet::new()
        };
        CachedSourceEntry::new_with_retained_message_keys(
            identity,
            path,
            SourceFingerprint::from_path(path).unwrap(),
            messages,
            &retained_keys,
        )
    }

    fn assert_cancellation_shard_is_old_or_merged(
        identity: CacheIdentity,
        path: &Path,
        label: usize,
    ) -> bool {
        let shard = cache_shard_path(identity, path);
        let entries = match read_shard(&shard, identity) {
            ShardReadStatus::Loaded(entries) => entries,
            other => panic!(
                "canonical shard {} did not decode as current: {}",
                shard.display(),
                shard_read_status_name(&other)
            ),
        };
        let entry = entries
            .iter()
            .find(|entry| entry.path.to_path_buf() == path)
            .expect("canonical shard must contain its source entry");
        let keys: HashSet<&str> = entry
            .messages
            .iter()
            .filter_map(|message| message.dedup_key.as_deref())
            .collect();
        let live_key = format!("msg_live_{label}:req_live_{label}");
        let retained_key = format!("msg_retained_{label}:req_retained_{label}");
        assert_eq!(
            keys,
            HashSet::from([live_key.as_str(), retained_key.as_str()]),
            "old and merged-new snapshots must both retain live and cache-only keys"
        );
        assert_eq!(
            entry.retained_message_keys(),
            HashSet::from([retained_key]),
            "cache-only provenance must survive every cancellation point"
        );
        let live_input = entry
            .messages
            .iter()
            .find(|message| message.dedup_key.as_deref() == Some(live_key.as_str()))
            .unwrap()
            .tokens
            .input;
        assert!(
            matches!(live_input, 10 | 100),
            "canonical must be exactly the old or merged-new snapshot, got live input {live_input}"
        );
        live_input == 100
    }

    fn shard_read_status_name(status: &ShardReadStatus) -> &'static str {
        match status {
            ShardReadStatus::Missing => "missing",
            ShardReadStatus::Stale => "stale",
            ShardReadStatus::Invalid(_) => "invalid",
            ShardReadStatus::Loaded(_) => "loaded",
            ShardReadStatus::Migrated(_) => "migrated",
        }
    }

    fn cancellation_hidden_temps(identity: CacheIdentity) -> Vec<PathBuf> {
        let dir = cache_shard_dir().unwrap().join(identity.namespace);
        let Ok(entries) = std::fs::read_dir(dir) else {
            return Vec::new();
        };
        entries
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with('.') && name.ends_with(".tmp"))
            })
            .collect()
    }

    #[test]
    fn source_cache_abort_child() {
        let Ok(paths_json) = std::env::var(SOURCE_CACHE_ABORT_PATHS_ENV) else {
            return;
        };
        let paths: Vec<PathBuf> = serde_json::from_str(&paths_json).unwrap();
        let identity = CacheIdentity::for_client(ClientId::Claude);
        let mut cache = SourceMessageCache::load();
        for (label, path) in paths.iter().enumerate() {
            cache.insert(cancellation_entry(identity, path, label, 100, false));
        }
        cache.save_if_dirty();
        panic!("configured source-cache abort point was not reached");
    }

    #[test]
    #[serial_test::serial]
    fn source_cache_abort_matrix_preserves_canonical_retained_history() {
        for point in [
            "before-temp",
            "after-temp-sync",
            "after-rename",
            "mid-batch",
        ] {
            let temp_home = TempDir::new().unwrap();
            let _cache_env = sandbox_cache_env(temp_home.path());
            let source_dir = TempDir::new().unwrap();
            let identity = CacheIdentity::for_client(ClientId::Claude);
            let (first, second) = write_sources_in_distinct_shards(&source_dir, identity);
            let paths = if point == "mid-batch" {
                vec![first, second]
            } else {
                vec![first]
            };

            let mut seed = SourceMessageCache::load();
            for (label, path) in paths.iter().enumerate() {
                seed.insert(cancellation_entry(identity, path, label, 10, true));
            }
            seed.save_if_dirty();
            for (label, path) in paths.iter().enumerate() {
                assert!(!assert_cancellation_shard_is_old_or_merged(
                    identity, path, label
                ));
            }

            let marker = temp_home.path().join(format!("abort-{point}.marker"));
            std::fs::write(&marker, b"").unwrap();
            let mut child = std::process::Command::new(std::env::current_exe().unwrap())
                .arg("--exact")
                .arg("message_cache::tests::source_cache_abort_child")
                .arg("--nocapture")
                .env(SOURCE_CACHE_ABORT_POINT_ENV, point)
                .env(SOURCE_CACHE_ABORT_MARKER_ENV, &marker)
                // A fresh child initializes Rayon's global pool from this value.
                // Serial shard lanes make the mid-batch snapshot deterministic:
                // exactly one canonical commits before the abort.
                .env("RAYON_NUM_THREADS", "1")
                .env(
                    SOURCE_CACHE_ABORT_PATHS_ENV,
                    serde_json::to_string(&paths).unwrap(),
                )
                .spawn()
                .unwrap();
            // Poll the real condition (the child's exit status) instead of
            // blocking on `wait_timeout`. That crate parks on a SIGCHLD
            // self-pipe after one initial `try_wait`; under a ptrace-based
            // coverage tracer (cargo-tarpaulin's default engine) the tracer
            // interposes on the child's death, the SIGCHLD the parked wait
            // relies on is consumed or arrives before the handler exists, and
            // this test slept the full 60 seconds next to an already-dead
            // child (CI /proc sampling showed the child as a zombie within
            // seconds while this wait still blocked).
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
            let status = loop {
                match child.try_wait().unwrap() {
                    Some(status) => break status,
                    None if std::time::Instant::now() >= deadline => {
                        let _ = child.kill();
                        let _ = child.wait();
                        panic!("{point}: abort child exceeded 60-second bound");
                    }
                    None => std::thread::sleep(std::time::Duration::from_millis(25)),
                }
            };
            assert!(!status.success(), "{point}: child must abort");
            assert_eq!(
                std::fs::read_to_string(&marker).unwrap(),
                point,
                "{point}: child must durably mark the exact abort hook reached"
            );
            assert_ne!(
                status.code(),
                Some(101),
                "{point}: child panicked instead of hitting process::abort"
            );

            let mut merged_count = 0;
            for (label, path) in paths.iter().enumerate() {
                if assert_cancellation_shard_is_old_or_merged(identity, path, label) {
                    merged_count += 1;
                }
            }
            match point {
                "before-temp" | "after-temp-sync" => assert_eq!(merged_count, 0),
                "after-rename" => assert_eq!(merged_count, 1),
                "mid-batch" => assert_eq!(merged_count, 1),
                _ => unreachable!(),
            }

            // The normal lazy loader scans the namespace directory. Any hidden
            // temp left by the killed child must be ignored there too, not only
            // by the direct canonical decoder above.
            let loaded = SourceMessageCache::load();
            for (label, path) in paths.iter().enumerate() {
                let entry = loaded
                    .get(identity, path)
                    .expect("canonical entry must reload after process abort");
                let keys: HashSet<String> = entry
                    .messages
                    .iter()
                    .filter_map(|message| message.dedup_key.clone())
                    .collect();
                assert_eq!(
                    keys,
                    HashSet::from([
                        format!("msg_live_{label}:req_live_{label}"),
                        format!("msg_retained_{label}:req_retained_{label}"),
                    ])
                );
            }

            let hidden_temps = cancellation_hidden_temps(identity);
            if point == "after-temp-sync" {
                assert_eq!(hidden_temps.len(), 1, "synced temp must remain after abort");
                let loaded = SourceMessageCache::load();
                for path in &paths {
                    assert!(
                        loaded.get(identity, path).is_some(),
                        "hidden temp must not shadow the canonical shard"
                    );
                }
            }

            let mut retry = SourceMessageCache::load();
            for (label, path) in paths.iter().enumerate() {
                retry.insert(cancellation_entry(identity, path, label, 100, false));
            }
            retry.save_if_dirty();
            for (label, path) in paths.iter().enumerate() {
                assert!(
                    assert_cancellation_shard_is_old_or_merged(identity, path, label),
                    "{point}: retry must commit merged-new snapshot"
                );
            }
        }
    }

    fn synthetic_placeholder_message(session_id: &str, dedup_key: &str) -> UnifiedMessage {
        let mut message = keyed_message(ClientId::Claude.as_str(), session_id, dedup_key);
        message.model_id = " <SYNTHETIC> ".to_string().into();
        message.provider_id = "unknown".to_string().into();
        message
    }

    /// "Nothing was retained" and "this entry predates retention provenance"
    /// both leave the index vector without any real index, and they need
    /// opposite handling: the first is a warm hit, the second has to be
    /// rebuilt from the live transcript. Only the marker separates them.
    #[test]
    fn test_claude_entry_reports_retention_provenance_only_once_recorded() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("session.jsonl");
        std::fs::write(&path, "{}").unwrap();
        let identity = CacheIdentity::for_client(ClientId::Claude);
        let live = keyed_message(ClientId::Claude.as_str(), "session", "msg_live:req_live");
        let retained = keyed_message(ClientId::Claude.as_str(), "session", "msg_old:req_old");

        let legacy = entry_with_messages(identity, &path, vec![live.clone(), retained.clone()]);
        assert!(
            legacy.needs_retention_provenance_migration(),
            "an entry written before the marker existed has to be rebuilt"
        );
        assert!(legacy.retained_message_keys().is_empty());

        let nothing_retained = CachedSourceEntry::new_with_retained_message_keys(
            identity,
            &path,
            SourceFingerprint::from_path(&path).unwrap(),
            vec![live.clone()],
            &HashSet::new(),
        );
        assert!(
            !nothing_retained.needs_retention_provenance_migration(),
            "an entry that retained nothing is current, not legacy — rebuilding \
             it on every scan would make the upgrade cost permanent"
        );
        assert!(nothing_retained.retained_message_keys().is_empty());

        let with_retained = CachedSourceEntry::new_with_retained_message_keys(
            identity,
            &path,
            SourceFingerprint::from_path(&path).unwrap(),
            vec![live, retained],
            &HashSet::from(["msg_old:req_old".to_string()]),
        );
        assert!(!with_retained.needs_retention_provenance_migration());
        assert_eq!(
            with_retained.retained_message_keys(),
            HashSet::from(["msg_old:req_old".to_string()])
        );

        // A Codex entry uses the same vector for real fallback-timestamp
        // indices and must never be mistaken for a Claude rebuild candidate.
        let codex = entry_with_messages(
            CacheIdentity::for_client(ClientId::Codex),
            &path,
            vec![keyed_message(ClientId::Codex.as_str(), "session", "key")],
        );
        assert!(!codex.needs_retention_provenance_migration());
    }

    #[test]
    #[serial_test::serial]
    fn test_loading_claude_cache_removes_synthetic_placeholder_rows_without_retiring_history() {
        let temp_home = TempDir::new().unwrap();
        let _cache_env = sandbox_cache_env(temp_home.path());

        {
            let source_dir = TempDir::new().unwrap();
            let path = source_dir.path().join("conversation.jsonl");
            std::fs::write(&path, b"{\"id\":\"live\"}\n").unwrap();
            let identity = CacheIdentity::for_client(ClientId::Claude);
            let real_live = keyed_message("claude", "session", "live:req_live");
            let real_retained = keyed_message("claude", "session", "old:req_old");
            let synthetic_assistant =
                synthetic_placeholder_message("session", "synthetic:req_synthetic");
            let mut synthetic_tool_result = synthetic_placeholder_message(
                "session",
                "claude:tool_result:conversation:tool_result:toolu_1",
            );
            synthetic_tool_result.tokens.input = 100;

            let mut seed = SourceMessageCache::default();
            seed.insert(entry_with_messages(
                identity,
                &path,
                vec![
                    real_live.clone(),
                    real_retained.clone(),
                    synthetic_assistant,
                    synthetic_tool_result,
                ],
            ));
            seed.save_if_dirty();

            let mut repaired = SourceMessageCache::load();
            let entry = repaired
                .get(identity, &path)
                .expect("current Claude cache entry should load");
            assert_eq!(entry.messages.len(), 2);
            assert_eq!(
                entry
                    .messages
                    .iter()
                    .filter_map(|message| message.dedup_key.as_deref())
                    .collect::<HashSet<_>>(),
                HashSet::from(["live:req_live", "old:req_old"]),
                "the targeted migration must retain real live and compacted history"
            );
            repaired.save_if_dirty();

            let shard_path = cache_shard_path(identity, &path);
            assert!(matches!(
                read_shard(&shard_path, identity),
                ShardReadStatus::Loaded(entries)
                    if entries.len() == 1
                        && entries[0].messages.len() == 2
                        && entries[0]
                            .messages
                            .iter()
                            .all(|message| message.model_id != " <SYNTHETIC> ")
            ));
        }
    }

    #[test]
    #[serial_test::serial]
    fn test_claude_cache_save_does_not_restore_synthetic_history_from_another_writer() {
        let temp_home = TempDir::new().unwrap();
        let _cache_env = sandbox_cache_env(temp_home.path());

        {
            let source_dir = TempDir::new().unwrap();
            let path = source_dir.path().join("conversation.jsonl");
            std::fs::write(&path, b"{\"id\":\"live\"}\n").unwrap();
            let identity = CacheIdentity::for_client(ClientId::Claude);
            let real = keyed_message("claude", "session", "live:req_live");
            let synthetic = synthetic_placeholder_message("session", "synthetic:req_synthetic");

            let mut seed = SourceMessageCache::default();
            seed.insert(entry_with_messages(
                identity,
                &path,
                vec![real.clone(), synthetic],
            ));
            seed.save_if_dirty();

            // Simulate a process that parsed the live source after a compaction
            // while an old on-disk entry still carries the synthetic notice.
            // The normal retained-history merge would bring the globally stable
            // synthetic key back, so sanitation must run after that merge too.
            let mut fresh_writer = SourceMessageCache::default();
            fresh_writer.insert(entry_with_messages(identity, &path, vec![real]));
            fresh_writer.save_if_dirty();

            let shard_path = cache_shard_path(identity, &path);
            assert!(matches!(
                read_shard(&shard_path, identity),
                ShardReadStatus::Loaded(entries)
                    if entries.len() == 1
                        && entries[0].messages.len() == 1
                        && entries[0].messages[0].dedup_key.as_deref() == Some("live:req_live")
            ));
        }
    }

    /// A Claude entry can hold assistant turns the live transcript no longer
    /// contains (an in-place compaction dropped them). Two processes scanning
    /// at once therefore hold genuinely different histories for one path, and
    /// the wholesale last-writer-wins replace would retire the loser's turns
    /// for good — the live file cannot hand them back.
    #[test]
    #[serial_test::serial]
    fn test_save_if_dirty_unions_retained_history_for_the_same_path() {
        let temp_home = TempDir::new().unwrap();
        let _cache_env = sandbox_cache_env(temp_home.path());

        {
            let source_dir = TempDir::new().unwrap();
            let path = source_dir.path().join("conversation.jsonl");
            std::fs::write(&path, b"{\"id\":\"live\"}\n").unwrap();
            let identity = CacheIdentity::for_client(ClientId::Claude);
            let namespace = ClientId::Claude.as_str();

            // Both processes carry the turn the file still has. Only the first
            // ever observed the one a compaction later removed.
            let mut shared_complete = keyed_message(namespace, "session", "msg_shared:req_shared");
            shared_complete.tokens.input = 2_000;
            shared_complete.tokens.output = 999;
            let mut shared_partial = shared_complete.clone();
            shared_partial.tokens.input = 200;
            shared_partial.tokens.output = 60;
            let observed_only_by_first =
                keyed_message(namespace, "session", "msg_dropped:req_dropped");

            let mut observer = SourceMessageCache::load();
            observer.insert(entry_with_messages(
                identity,
                &path,
                vec![shared_complete, observed_only_by_first],
            ));
            observer.save_if_dirty();

            let mut latecomer = SourceMessageCache::load();
            latecomer.insert(entry_with_messages(identity, &path, vec![shared_partial]));
            latecomer.save_if_dirty();

            let loaded = SourceMessageCache::load();
            let entry = loaded.get(identity, &path).expect("entry should survive");
            let keys: HashSet<&str> = entry
                .messages
                .iter()
                .filter_map(|message| message.dedup_key.as_deref())
                .collect();
            assert!(
                keys.contains("msg_dropped:req_dropped"),
                "a concurrent writer must not discard history it never saw, got {keys:?}"
            );
            assert_eq!(
                entry.messages.len(),
                2,
                "and must not duplicate the shared turn"
            );
            let shared = entry
                .messages
                .iter()
                .find(|message| message.dedup_key.as_deref() == Some("msg_shared:req_shared"))
                .expect("the shared turn should survive");
            assert_eq!(shared.tokens.input, 2_000);
            assert_eq!(shared.tokens.output, 999);
            assert_eq!(
                entry.retained_message_keys(),
                HashSet::from(["msg_dropped:req_dropped".to_string()]),
                "only the row absent from the current source is retained"
            );
        }
    }

    /// The union is scoped to keys that stay valid wherever the message is
    /// written. A Claude tool-result key embeds the transcript's file stem, so
    /// a carried-forward copy could never collapse against the same tool
    /// result replayed into a forked transcript — both would count.
    #[test]
    #[serial_test::serial]
    fn test_save_if_dirty_does_not_union_path_scoped_keys() {
        let temp_home = TempDir::new().unwrap();
        let _cache_env = sandbox_cache_env(temp_home.path());

        {
            let source_dir = TempDir::new().unwrap();
            let path = source_dir.path().join("conversation.jsonl");
            std::fs::write(&path, b"{\"id\":\"live\"}\n").unwrap();
            let identity = CacheIdentity::for_client(ClientId::Claude);
            let namespace = ClientId::Claude.as_str();

            let shared = keyed_message(namespace, "session", "msg_shared:req_shared");
            let tool_result = keyed_message(
                namespace,
                "session",
                "claude:tool_result:conversation:tool_result:toolu_1",
            );

            let mut observer = SourceMessageCache::load();
            observer.insert(entry_with_messages(
                identity,
                &path,
                vec![shared.clone(), tool_result],
            ));
            observer.save_if_dirty();

            let mut latecomer = SourceMessageCache::load();
            latecomer.insert(entry_with_messages(identity, &path, vec![shared]));
            latecomer.save_if_dirty();

            let loaded = SourceMessageCache::load();
            let entry = loaded.get(identity, &path).expect("entry should survive");
            assert_eq!(
                entry.messages.len(),
                1,
                "path-scoped keys must not outlive the bytes that produced them"
            );
        }
    }

    /// The union exists only for namespaces that retain history. Everywhere
    /// else the live file is the whole truth, so a stale entry must still be
    /// replaced outright rather than accumulating.
    #[test]
    #[serial_test::serial]
    fn test_save_if_dirty_still_replaces_entries_for_non_retaining_clients() {
        let temp_home = TempDir::new().unwrap();
        let _cache_env = sandbox_cache_env(temp_home.path());

        {
            let source_dir = TempDir::new().unwrap();
            let path = source_dir.path().join("rollout.jsonl");
            std::fs::write(&path, b"{\"id\":\"live\"}\n").unwrap();
            let identity = CacheIdentity::for_client(ClientId::Codex);
            let namespace = ClientId::Codex.as_str();

            let mut observer = SourceMessageCache::load();
            observer.insert(entry_with_messages(
                identity,
                &path,
                vec![
                    keyed_message(namespace, "session", "codex-key-a"),
                    keyed_message(namespace, "session", "codex-key-b"),
                ],
            ));
            observer.save_if_dirty();

            let mut latecomer = SourceMessageCache::load();
            latecomer.insert(entry_with_messages(
                identity,
                &path,
                vec![keyed_message(namespace, "session", "codex-key-a")],
            ));
            latecomer.save_if_dirty();

            let loaded = SourceMessageCache::load();
            let entry = loaded.get(identity, &path).expect("entry should survive");
            assert_eq!(entry.messages.len(), 1);
        }
    }

    #[cfg(unix)]
    #[test]
    fn test_cached_path_preserves_non_utf8_bytes() {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;

        let path = PathBuf::from(OsString::from_vec(vec![0x66, 0x6f, 0x80, 0x6f]));
        let cached_path = CachedPath::from_path(&path);

        assert_eq!(cached_path.to_path_buf(), path);
    }

    /// One file reached under both separators is one cache entry.
    ///
    /// A scan spells a discovered transcript with both: the root half comes
    /// from `format!("{root}/{relative}")` and the children below it from
    /// `Path::join`. Keying on the raw code units made those two spellings two
    /// entries for one file, so the cache could never hit.
    #[cfg(windows)]
    #[test]
    fn cached_path_identity_folds_the_two_windows_separators() {
        use std::collections::hash_map::DefaultHasher;
        use std::hash::{Hash, Hasher};

        fn hash_of(path: &CachedPath) -> u64 {
            let mut hasher = DefaultHasher::new();
            path.hash(&mut hasher);
            hasher.finish()
        }

        let mixed = CachedPath::from_path(Path::new(r"C:\home/.claude/projects\demo\s.jsonl"));
        let native = CachedPath::from_path(Path::new(r"C:\home\.claude\projects\demo\s.jsonl"));

        assert_eq!(mixed, native, "both spellings name one file");
        assert_eq!(hash_of(&mixed), hash_of(&native), "Hash must match Eq");

        let mut digests = Vec::new();
        for path in [&mixed, &native] {
            let mut hasher = Sha256::new();
            path.update_digest(&mut hasher);
            digests.push(hasher.finalize());
        }
        assert_eq!(
            digests[0], digests[1],
            "the shard digest must agree too, or one file lands in two shards"
        );

        // The stored spelling is untouched: `to_path_buf` still round-trips,
        // which `SourceMessageCache` relies on to stat the file it cached.
        assert_eq!(
            mixed.to_path_buf(),
            PathBuf::from(r"C:\home/.claude/projects\demo\s.jsonl")
        );

        // Different files stay different.
        let other = CachedPath::from_path(Path::new(r"C:\home\.claude\projects\demo\t.jsonl"));
        assert_ne!(mixed, other);
    }

    /// After `\\?\` the object manager stops translating, so `/` is an ordinary
    /// character in a name rather than a separator. Folding it there would merge
    /// two genuinely different paths.
    #[cfg(windows)]
    #[test]
    fn cached_path_identity_leaves_verbatim_paths_alone() {
        let with_slash = CachedPath::from_path(Path::new(r"\\?\C:\dir/name\f.jsonl"));
        let with_backslash = CachedPath::from_path(Path::new(r"\\?\C:\dir\name\f.jsonl"));

        assert_ne!(
            with_slash, with_backslash,
            "inside the verbatim namespace `/` is part of the name, not a separator"
        );
    }
    // Include inside message_cache.rs #[cfg(test)] mod tests, where `use super::*` exists.
    // Frozen bytes are independent of candidate UnifiedMessage fields. Linux x86_64 fixture paths.
    // This tests the candidate loader, NOT merely serialization of candidate types.
    #[test]
    fn provider_pricing_frozen_wire_layouts_keep_historical_messages() {
        let cases: &[(u32, bool, &[u8])] = &[
            (
                4,
                false,
                include_bytes!("../tests/fixtures/billing-cache/generic-v4.bin"),
            ),
            (
                5,
                false,
                include_bytes!("../tests/fixtures/billing-cache/generic-v5.bin"),
            ),
            (
                6,
                false,
                include_bytes!("../tests/fixtures/billing-cache/generic-v6.bin"),
            ),
            (
                7,
                false,
                include_bytes!("../tests/fixtures/billing-cache/generic-v7.bin"),
            ),
            (
                8,
                false,
                include_bytes!("../tests/fixtures/billing-cache/generic-v8.bin"),
            ),
            (
                9,
                false,
                include_bytes!("../tests/fixtures/billing-cache/generic-v9.bin"),
            ),
            (
                10,
                false,
                include_bytes!("../tests/fixtures/billing-cache/generic-v10.bin"),
            ),
            (
                8,
                true,
                include_bytes!("../tests/fixtures/billing-cache/micode-v8.bin"),
            ),
            (
                9,
                true,
                include_bytes!("../tests/fixtures/billing-cache/micode-v9.bin"),
            ),
            (
                10,
                true,
                include_bytes!("../tests/fixtures/billing-cache/micode-v10.bin"),
            ),
            (
                11,
                true,
                include_bytes!("../tests/fixtures/billing-cache/micode-v11.bin"),
            ),
        ];
        for &(version, micode, bytes) in cases {
            let dir = tempfile::TempDir::new().unwrap();
            let path = dir.path().join("frozen.bin");
            std::fs::write(&path, bytes).unwrap();
            // Real released parser identity; don't patch the envelope to hide a lossy parser bump.
            let identity = CacheIdentity::for_client(if micode {
                ClientId::MiMoCode
            } else {
                ClientId::Claude
            });
            let entries = match read_shard(&path, identity) {
                ShardReadStatus::Migrated(entries) | ShardReadStatus::Loaded(entries) => entries,
                _ => panic!(
                    "released {} v{} must survive",
                    if micode { "micode" } else { "generic" },
                    version
                ),
            };
            assert_eq!(entries.len(), 1);
            let entry = &entries[0];
            assert_eq!(entry.messages.len(), 3);
            let message_version = if micode { version - 1 } else { version };
            for (i, m) in entry.messages.iter().enumerate() {
                assert_eq!(m.tokens.input, 110000);
                assert_eq!(m.tokens.output, 70000);
                assert_eq!(m.tokens.cache_read, 30000);
                assert_eq!(m.tokens.cache_write, 100000);
                assert_eq!(
                    m.tokens.cache_write_1h,
                    if message_version >= 9 { 25000 } else { 0 }
                );
                assert_eq!(m.tokens.reasoning, 13000);
                assert_eq!(
                    m.service_tier.as_deref(),
                    if message_version >= 8 {
                        Some("priority")
                    } else {
                        None
                    }
                );
                assert_eq!(
                    m.parent_session_id.as_deref(),
                    if message_version >= 10 {
                        Some("fixture-parent")
                    } else {
                        None
                    }
                );
                assert_eq!(m.provider_id, "anthropic");
                assert_eq!(m.message_count, 2);
                assert_eq!(m.cost, [7.25, 0.0, 0.375][i]);
                assert_eq!(
                    m.cost_source,
                    if i == 0 {
                        crate::sessions::CostSource::Estimated
                    } else {
                        crate::sessions::CostSource::ProviderReported
                    }
                );
                assert_eq!(
                    m.dedup_key.as_deref(),
                    Some(
                        [
                            "uuid:live-estimate",
                            "uuid:compacted-authoritative-zero",
                            "uuid:compacted-authoritative-paid"
                        ][i]
                    )
                );
                assert!(matches!(
                    m.billing_identity,
                    crate::sessions::BillingIdentity::Unknown
                ));
            }
            if micode {
                let rows = entry
                    .micode_metadata
                    .as_ref()
                    .expect("MiCode provenance preserved");
                assert_eq!(rows.len(), 3);
                for (i, row) in rows.iter().enumerate() {
                    assert_eq!(row.session_created_bits, Some(1780000000000.0f64.to_bits()));
                    assert_eq!(
                        row.row.created_bits,
                        (1780000000000.125f64 + i as f64).to_bits()
                    );
                    assert_eq!(
                        row.row.completed_bits,
                        Some((1780000000050.625f64 + i as f64).to_bits())
                    );
                    assert_eq!(row.row.has_embedded_id, i != 1);
                }
            } else {
                // The literal producer recorded generation 2. Its retained set
                // remains trustworthy even though the live parser must rebuild.
                assert_eq!(entry.fallback_timestamp_indices, vec![1, 2, usize::MAX - 1]);
                assert!(entry.needs_retention_provenance_migration());
                assert!(entry.holds_retained_history());
            }
            let rewritten = dir.path().join("rewritten.bin");
            write_shard_with_limit(&rewritten, identity, &entries, MAX_CACHE_SHARD_BYTES).unwrap();
            match read_shard(&rewritten, identity) {
                ShardReadStatus::Loaded(again) => {
                    assert_eq!(again[0].messages, entry.messages);
                    assert_eq!(again[0].micode_metadata, entry.micode_metadata);
                }
                _ => panic!("rewritten fixture must be current and warm"),
            }
            assert_eq!(
                std::fs::read(&path).unwrap(),
                bytes,
                "read/migration cannot overwrite fixture input"
            );
        }
    }
    #[test]
    #[serial_test::serial]
    fn legacy_missing_sources_are_pruned_except_retained_claude_history() {
        let home = TempDir::new().unwrap();
        let _env = sandbox_cache_env(home.path());
        for client in [
            ClientId::Codex,
            ClientId::OpenCode,
            ClientId::MiMoCode,
            ClientId::Claude,
        ] {
            let identity = CacheIdentity::for_client(client);
            let source = write_temp_file(b"synthetic legacy source");
            let path = source.path().to_path_buf();
            let mut entry = test_entry(identity, &path, "legacy-missing");
            entry.billing_identity_generation = 0;
            let mut cache = SourceMessageCache::load();
            cache.insert(entry);
            cache.save_if_dirty();
            drop(source);
            let mut cache = SourceMessageCache::load();
            let retained = client == ClientId::Claude;
            assert_eq!(cache.get(identity, &path).is_some(), retained, "{client:?}");
            cache.save_if_dirty();
            assert_eq!(
                SourceMessageCache::load().get(identity, &path).is_some(),
                retained,
                "{client:?}"
            );
        }
    }

    #[test]
    fn previous_claude_advisor_generation_rebuilds_without_inventing_retention() {
        let source = write_temp_file(b"synthetic Claude source");
        let identity = CacheIdentity::for_client(ClientId::Claude);
        let mut entry = test_entry(identity, source.path(), "previous-advisor-generation");
        // Generation 2 already recorded whether compacted history was retained,
        // but needs one live rebuild to synchronize advisor billing identities.
        entry.fallback_timestamp_indices = vec![usize::MAX - 1];
        assert!(entry.needs_retention_provenance_migration());
        assert!(!entry.holds_retained_history());
        entry.fallback_timestamp_indices.insert(0, 0);
        assert!(entry.holds_retained_history());
        entry.fallback_timestamp_indices.clear();
        assert!(
            entry.holds_retained_history(),
            "pre-provenance history remains conservative"
        );
    }

    #[test]
    #[serial_test::serial]
    fn claude_retention_generations_survive_sanitation_and_missing_source_reload() {
        let home = TempDir::new().unwrap();
        let _env = sandbox_cache_env(home.path());
        let identity = CacheIdentity::for_client(ClientId::Claude);
        for marker in [
            None,
            Some(usize::MAX),
            Some(usize::MAX - 1),
            Some(CLAUDE_RETENTION_PROVENANCE_MARKER),
        ] {
            for retained in [false, true] {
                let source = write_temp_file(b"synthetic Claude source");
                let path = source.path().to_path_buf();
                let real = keyed_message("claude", "session", "live:req_live");
                let synthetic = synthetic_placeholder_message("session", "synthetic:req_synthetic");
                let mut entry = entry_with_messages(identity, &path, vec![synthetic, real]);
                entry.fallback_timestamp_indices = if retained { vec![1] } else { Vec::new() };
                entry.fallback_timestamp_indices.extend(marker);
                assert!(entry.remove_claude_synthetic_placeholders());
                assert_eq!(entry.messages.len(), 1);
                assert_eq!(entry.retention_provenance_marker(), marker);
                assert_eq!(
                    entry.needs_retention_provenance_migration(),
                    marker != Some(CLAUDE_RETENTION_PROVENANCE_MARKER)
                );
                assert_eq!(entry.holds_retained_history(), retained || marker.is_none());
                assert_eq!(
                    entry.retained_message_keys().contains("live:req_live"),
                    retained
                );
                let mut cache = SourceMessageCache::load();
                cache.insert(entry);
                cache.save_if_dirty();
                let mut cache = SourceMessageCache::load();
                let loaded = cache.get(identity, &path).unwrap();
                assert_eq!(loaded.retention_provenance_marker(), marker);
                assert_eq!(
                    loaded.holds_retained_history(),
                    retained || marker.is_none()
                );
                drop(source);
                let should_remain = retained || marker.is_none();
                assert_eq!(
                    cache
                        .missing_claude_history(&[path.parent().unwrap().to_path_buf()])
                        .iter()
                        .any(|entry| entry.path.to_path_buf() == path),
                    should_remain
                );
                cache.save_if_dirty();
                let mut missing = SourceMessageCache::load();
                assert_eq!(missing.get(identity, &path).is_some(), should_remain);
                missing.save_if_dirty();
                assert_eq!(
                    SourceMessageCache::load().get(identity, &path).is_some(),
                    should_remain
                );
            }
        }
    }

    #[test]
    #[serial_test::serial]
    fn missing_generation_three_claude_history_clears_only_tool_result_billing() {
        let home = TempDir::new().unwrap();
        let _env = sandbox_cache_env(home.path());
        let identity = CacheIdentity::for_client(ClientId::Claude);
        let source = write_temp_file(b"synthetic Claude source");
        let path = source.path().to_path_buf();
        let mut tool = keyed_message(
            "claude",
            "session",
            "claude:tool_result:session:tool_result:toolu_billing",
        );
        tool.billing_identity = crate::sessions::BillingIdentity::Known {
            id: "stale-session-route".into(),
            origin: crate::sessions::BillingIdentityOrigin::ExplicitSession,
        };
        let mut retained = keyed_message("claude", "session", "retained:req");
        retained.billing_identity = crate::sessions::BillingIdentity::Known {
            id: "record-route".into(),
            origin: crate::sessions::BillingIdentityOrigin::ExplicitRecord,
        };
        let mut entry = entry_with_messages(identity, &path, vec![tool, retained]);
        entry.fallback_timestamp_indices = vec![1, usize::MAX - 2];
        let mut cache = SourceMessageCache::load();
        cache.insert(entry);
        cache.save_if_dirty();
        drop(source);

        let mut cache = SourceMessageCache::load();
        let repaired = cache
            .get(identity, &path)
            .expect("retained history remains available without its source");
        assert_eq!(repaired.messages.len(), 2);
        assert_eq!(
            repaired.messages[0].billing_identity,
            crate::sessions::BillingIdentity::Unknown
        );
        assert_eq!(
            repaired.messages[1].billing_identity,
            crate::sessions::BillingIdentity::Known {
                id: "record-route".into(),
                origin: crate::sessions::BillingIdentityOrigin::ExplicitRecord,
            }
        );
        cache.save_if_dirty();
        let warm = SourceMessageCache::load()
            .get(identity, &path)
            .expect("sanitized retained history must survive the rewrite");
        assert_eq!(warm.messages, repaired.messages);
    }

    #[test]
    #[serial_test::serial]
    fn missing_claude_sources_without_retained_history_are_pruned() {
        let home = TempDir::new().unwrap();
        let _env = sandbox_cache_env(home.path());
        let identity = CacheIdentity::for_client(ClientId::Claude);
        for generation in [0, 1] {
            let source = write_temp_file(b"synthetic current Claude source");
            let path = source.path().to_path_buf();
            let mut entry = test_entry(identity, &path, "ordinary-missing");
            entry.fallback_timestamp_indices = vec![CLAUDE_RETENTION_PROVENANCE_MARKER];
            entry.billing_identity_generation = generation;
            assert!(!entry.holds_retained_history());
            let mut cache = SourceMessageCache::load();
            cache.insert(entry);
            cache.save_if_dirty();
            drop(source);
            let roots = [path.parent().unwrap().to_path_buf()];
            assert!(cache.missing_claude_history(&roots).is_empty());
            let mut reloaded = SourceMessageCache::load();
            assert!(reloaded.get(identity, &path).is_none());
            reloaded.save_if_dirty();
            assert!(SourceMessageCache::load().get(identity, &path).is_none());
        }
    }

    #[test]
    #[serial_test::serial]
    fn failed_shard_decode_never_overwrites_original_bytes_on_save() {
        let home = TempDir::new().unwrap();
        let _env = sandbox_cache_env(home.path());
        let source = write_temp_file(b"synthetic source");
        let identity = CacheIdentity::for_client(ClientId::Claude);
        let mut cache = SourceMessageCache::load();
        cache.insert(test_entry(identity, source.path(), "before-corruption"));
        cache.save_if_dirty();
        let shard = cache_shard_path(identity, source.path());
        let original = b"synthetic truncated wire payload";
        std::fs::write(&shard, original).unwrap();
        let mut cache = SourceMessageCache::load();
        assert!(cache.get(identity, source.path()).is_none());
        cache.insert(test_entry(identity, source.path(), "newly-parsed"));
        cache.save_if_dirty();
        assert_eq!(std::fs::read(shard).unwrap(), original);
    }

    #[test]
    #[serial_test::serial]
    fn malformed_claude_retention_index_never_overwrites_original_bytes() {
        let home = TempDir::new().unwrap();
        let _env = sandbox_cache_env(home.path());
        let source = write_temp_file(b"synthetic source");
        let identity = CacheIdentity::for_client(ClientId::Claude);
        let mut entry = entry_with_messages(
            identity,
            source.path(),
            vec![
                keyed_message("claude", "session", "live:req"),
                keyed_message("claude", "session", "retained:req"),
            ],
        );
        entry.fallback_timestamp_indices =
            vec![entry.messages.len(), CLAUDE_RETENTION_PROVENANCE_MARKER];
        let shard = cache_shard_path(identity, source.path());
        ensure_cache_dir(shard.parent().unwrap()).unwrap();
        write_shard_with_limit(&shard, identity, &[entry], MAX_CACHE_SHARD_BYTES).unwrap();
        let original = std::fs::read(&shard).unwrap();
        match read_shard(&shard, identity) {
            ShardReadStatus::Invalid(error) => {
                assert!(error.contains("retained-history index is out of bounds"));
            }
            _ => panic!("semantic corruption must be visible as an invalid shard"),
        }
        let path = source.path().to_path_buf();
        drop(source);

        let mut cache = SourceMessageCache::load();
        assert!(cache.get(identity, &path).is_none());
        std::fs::write(&path, b"recreated source").unwrap();
        cache.insert(test_entry(identity, &path, "newly-parsed"));
        cache.save_if_dirty();
        assert_eq!(std::fs::read(&shard).unwrap(), original);

        drop(cache);
        let mut retry = SourceMessageCache::load();
        assert!(retry.get(identity, &path).is_none());
        retry.insert(test_entry(identity, &path, "second-process-retry"));
        retry.save_if_dirty();
        assert_eq!(std::fs::read(shard).unwrap(), original);
    }

    #[test]
    #[serial_test::serial]
    fn duplicate_cache_keys_never_overwrite_original_shard_bytes() {
        let home = TempDir::new().unwrap();
        let _env = sandbox_cache_env(home.path());
        let source = write_temp_file(b"synthetic source");
        let identity = CacheIdentity::for_client(ClientId::Claude);
        let first = entry_with_messages(
            identity,
            source.path(),
            vec![keyed_message("claude", "session", "first:req")],
        );
        let second = entry_with_messages(
            identity,
            source.path(),
            vec![keyed_message("claude", "session", "second:req")],
        );
        let shard = cache_shard_path(identity, source.path());
        ensure_cache_dir(shard.parent().unwrap()).unwrap();
        write_shard_with_limit(&shard, identity, &[first, second], MAX_CACHE_SHARD_BYTES).unwrap();
        let original = std::fs::read(&shard).unwrap();
        match read_shard(&shard, identity) {
            ShardReadStatus::Invalid(error) => {
                assert!(error.contains("duplicate cache entry"));
            }
            _ => panic!("duplicate cache keys must be visible as an invalid shard"),
        }

        let mut cache = SourceMessageCache::load();
        assert!(cache.get(identity, source.path()).is_none());
        cache.insert(test_entry(identity, source.path(), "newly-parsed"));
        cache.save_if_dirty();
        assert_eq!(std::fs::read(&shard).unwrap(), original);

        drop(cache);
        let mut retry = SourceMessageCache::load();
        assert!(retry.get(identity, source.path()).is_none());
        retry.insert(test_entry(identity, source.path(), "second-process-retry"));
        retry.save_if_dirty();
        assert_eq!(std::fs::read(shard).unwrap(), original);
    }

    #[test]
    #[serial_test::serial]
    fn preload_namespace_respects_lazy_loading_prunes_deleted_and_preserves_unlisted_and_retained()
    {
        let home = TempDir::new().unwrap();
        let _env = sandbox_cache_env(home.path());
        let data_dir = TempDir::new().unwrap();

        let codex = CacheIdentity::for_client(ClientId::Codex);
        let claude = CacheIdentity::for_client(ClientId::Claude);

        let mut known_codex = Vec::new();
        for idx in 0..8 {
            let path = data_dir.path().join(format!("codex-known-{idx}.jsonl"));
            std::fs::write(&path, format!("known-{idx}")).unwrap();
            known_codex.push(path);
        }
        let unlisted_existing = data_dir.path().join("codex-unlisted-existing.jsonl");
        std::fs::write(&unlisted_existing, b"unlisted-live").unwrap();
        let deleted_codex = data_dir.path().join("codex-deleted.jsonl");
        std::fs::write(&deleted_codex, b"will-delete").unwrap();

        let deleted_claude = data_dir.path().join("claude-retained-deleted.jsonl");
        std::fs::write(&deleted_claude, b"will-delete-claude").unwrap();

        let mut writer = SourceMessageCache::load();
        for (idx, path) in known_codex.iter().enumerate() {
            writer.insert(test_entry(codex, path, &format!("known-{idx}")));
        }
        writer.insert(test_entry(codex, &unlisted_existing, "unlisted"));
        writer.insert(test_entry(codex, &deleted_codex, "deleted"));
        writer.insert(entry_with_messages(
            claude,
            &deleted_claude,
            vec![keyed_message("claude", "retained-s", "msg:req")],
        ));
        writer.save_if_dirty();

        std::fs::remove_file(&deleted_codex).unwrap();
        std::fs::remove_file(&deleted_claude).unwrap();

        let mut cache = SourceMessageCache::load();
        cache.preload_namespace(ClientId::Codex.as_str(), std::iter::empty::<&Path>());
        assert!(!cache.namespace_is_loaded(ClientId::Codex.as_str()));
        assert_eq!(cache.loaded_namespace_count(), 0);

        cache.preload_namespace(ClientId::Codex.as_str(), &known_codex);
        assert!(cache.namespace_is_loaded(ClientId::Codex.as_str()));
        assert!(!cache.namespace_is_loaded(ClientId::Claude.as_str()));

        for path in &known_codex {
            assert!(cache.get(codex, path).is_some());
        }
        assert!(cache.get(codex, &unlisted_existing).is_some());
        assert!(cache.get(codex, &deleted_codex).is_none());
        assert!(cache.is_dirty());

        let live_claude = data_dir.path().join("claude-live.jsonl");
        std::fs::write(&live_claude, b"live").unwrap();
        cache.preload_namespace(ClientId::Claude.as_str(), [&live_claude]);
        let retained = cache
            .get(claude, &deleted_claude)
            .expect("retained Claude history must survive preload_namespace");
        assert!(retained.holds_retained_history());
    }

    #[test]
    #[serial_test::serial]
    fn striped_take_handles_concurrent_reads_dirty_entries_and_failed_save_dirty_flags() {
        let home = TempDir::new().unwrap();
        let _env = sandbox_cache_env(home.path());
        let data_dir = TempDir::new().unwrap();
        let codex = CacheIdentity::for_client(ClientId::Codex);

        let mut paths = Vec::new();
        for idx in 0..16 {
            let path = data_dir.path().join(format!("session-{idx:02}.jsonl"));
            std::fs::write(&path, format!("payload-{idx}")).unwrap();
            paths.push(path);
        }

        let mut writer = SourceMessageCache::load();
        for (idx, path) in paths.iter().enumerate() {
            writer.insert(test_entry(codex, path, &format!("s-{idx}")));
        }
        writer.save_if_dirty();

        let mut cache = SourceMessageCache::load();
        cache.preload_namespace(ClientId::Codex.as_str(), &paths);

        let dirty_path = data_dir.path().join("dirty-live.jsonl");
        std::fs::write(&dirty_path, b"dirty-payload").unwrap();
        cache.insert(test_entry(codex, &dirty_path, "dirty-session"));

        let taken: Vec<Option<CachedSourceEntry>> = paths
            .par_iter()
            .map(|path| cache.take(codex, path))
            .collect();
        assert!(taken
            .iter()
            .all(|entry| entry.as_ref().is_some_and(|e| !e.messages.is_empty())));
        for path in &paths {
            assert!(cache.entry_messages_released(codex, path));
        }

        let first_dirty = cache.take(codex, &dirty_path).unwrap();
        assert!(!first_dirty.messages.is_empty());
        assert!(!cache.entry_messages_released(codex, &dirty_path));

        // Failed save must keep slot.dirty so take() clones instead of draining.
        cache.save_if_dirty_with_limit(1);
        assert!(cache.is_dirty());
        let after_failed_save = cache.take(codex, &dirty_path).unwrap();
        assert!(!after_failed_save.messages.is_empty());
        assert!(!cache.entry_messages_released(codex, &dirty_path));

        cache.save_if_dirty();
        assert!(!cache.is_dirty());
        let after_commit = cache.take(codex, &dirty_path).unwrap();
        assert!(!after_commit.messages.is_empty());
        assert!(cache.entry_messages_released(codex, &dirty_path));
    }
}

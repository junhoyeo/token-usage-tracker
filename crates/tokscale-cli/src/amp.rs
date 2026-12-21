//! Amp thread sync.
//!
//! Amp keeps threads server-side, so there are no local thread files to scan.
//! `tokscale amp sync` exports them through the user's installed and
//! authenticated `amp` CLI into `<config>/amp-cache/threads/`, which the core
//! scanner then parses like any other local client. Credentials stay owned by
//! the Amp CLI; Tokscale never reads or stores them here.

use anyhow::{Context, Result};
use colored::Colorize;
use fs2::FileExt;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::fs::OpenOptions;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

mod export;
#[cfg(unix)]
mod interrupt;

const AMP_SYNC_DEFAULT_TIMEOUT: Duration = Duration::from_secs(60);
/// Reports and the TUI wait only briefly; submit uses the manual sync budget
/// so a single slow export can still finish without a separate sync command.
const AMP_AUTO_SYNC_TIMEOUT: Duration = Duration::from_secs(10);
/// Implicit syncs are skipped while the last attempt is younger than this, so
/// scripted report loops do not spawn `amp` on every run.
const AMP_AUTO_SYNC_FRESHNESS: Duration = Duration::from_secs(5 * 60);
const LIST_PAGE_SIZE: usize = 200;
const MAX_CONCURRENT_EXPORTS: usize = 4;
/// Bump when older cached projections can no longer be reused; a mismatched
/// index makes every thread pending again.
const INDEX_VERSION: u32 = 1;

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AmpSyncIndex {
    #[serde(default)]
    version: u32,
    #[serde(default)]
    last_attempt_at: Option<String>,
    /// Coverage of the *published* files in threads/, not of a pending refresh.
    #[serde(default)]
    complete: bool,
    /// Thread id -> `updated` at the last published export.
    #[serde(default)]
    threads: BTreeMap<String, String>,
    /// Exports waiting for the rest of their listing, outside the scanner root.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    staged: BTreeMap<String, String>,
    #[serde(default)]
    interrupted: bool,
}

#[derive(Debug, Deserialize)]
struct AmpThreadSummary {
    id: String,
    updated: String,
}

#[derive(Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncAmpResult {
    /// The thread list was fetched. Individual exports may still have failed
    /// or been cut off by the timeout; see `error`.
    pub synced: bool,
    pub listed: usize,
    pub exported: usize,
    pub unchanged: usize,
    pub failed: usize,
    /// Threads not attempted because the sync timeout elapsed.
    pub remaining: usize,
    /// The cached snapshot covers every thread from a successful listing.
    pub complete: bool,
    pub error: Option<String>,
}

#[derive(Debug, Default)]
pub struct AutoSyncAmpResult {
    pub warning: Option<String>,
    // Kept until the submit scan completes, including any rescan. Publishing
    // files under an exclusive lock cannot race the coverage declaration.
    snapshot: Option<fs::File>,
}

impl AutoSyncAmpResult {
    pub fn allows_full_history(&self) -> bool {
        self.snapshot.is_some()
    }
}

pub fn get_amp_cache_dir() -> PathBuf {
    crate::paths::get_config_dir().join("amp-cache")
}

fn threads_dir(cache_dir: &Path) -> PathBuf {
    cache_dir.join("threads")
}

fn index_path(cache_dir: &Path) -> PathBuf {
    cache_dir.join("index.json")
}

fn load_index(cache_dir: &Path) -> AmpSyncIndex {
    fs::read_to_string(index_path(cache_dir))
        .ok()
        .and_then(|content| serde_json::from_str(&content).ok())
        .unwrap_or_default()
}

fn write_index(cache_dir: &Path, index: &AmpSyncIndex) -> Result<()> {
    let json = serde_json::to_vec_pretty(index)?;
    crate::commands::usage::helpers::atomic_write_secret(&index_path(cache_dir), &json)?;
    Ok(())
}

fn ensure_private_dir(dir: &Path) -> Result<()> {
    if !dir.exists() {
        fs::create_dir_all(dir)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
        }
    }
    Ok(())
}

fn amp_binary_names() -> &'static [&'static str] {
    if cfg!(windows) {
        &["amp.exe", "amp.cmd"]
    } else {
        &["amp"]
    }
}

/// Resolve the Amp CLI: `PATH` first, then the standalone installer locations.
pub fn find_amp_binary() -> Option<PathBuf> {
    let names = amp_binary_names();
    let on_path = std::env::var_os("PATH").and_then(|path| {
        std::env::split_paths(&path)
            .flat_map(|dir| names.iter().map(move |name| dir.join(name)))
            .find(|candidate| candidate.is_file())
    });
    on_path.or_else(|| {
        let home = crate::paths::home_dir()?;
        [".amp/bin", ".local/share/amp/bin"]
            .iter()
            .flat_map(|dir| {
                let dir = home.join(dir);
                names.iter().map(move |name| dir.join(name))
            })
            .find(|candidate| candidate.is_file())
    })
}

fn run_amp_command<T, F, Fut>(
    binary: &Path,
    args: &[&str],
    timeout: Duration,
    drain_stdout: F,
) -> Result<T>
where
    T: Send,
    F: FnOnce(tokio::process::ChildStdout) -> Fut + Send,
    Fut: std::future::Future<Output = std::io::Result<T>>,
{
    use crate::commands::report::{run_command_with_stdout, ProcessScope};

    let mut cmd = Command::new(binary);
    // A logged-out CLI must fail instead of waiting on an interactive prompt.
    cmd.args(args).stdin(Stdio::null());
    #[cfg(unix)]
    let interrupt = interrupt::InterruptGuard::install()?;
    #[cfg(unix)]
    let scope = ProcessScope::Group {
        interrupted: interrupt
            .as_ref()
            .map(|_| interrupt::InterruptGuard::interrupted as fn() -> bool),
    };
    #[cfg(not(unix))]
    let scope = ProcessScope::Child;
    let (status, stdout, stderr) = run_command_with_stdout(cmd, timeout, None, drain_stdout, scope)
        .with_context(|| format!("`amp {}` failed", args.join(" ")))?;
    check_amp_status(args, status, &stderr)?;
    Ok(stdout)
}

pub(crate) fn run_amp(binary: &Path, args: &[&str], timeout: Duration) -> Result<Vec<u8>> {
    run_amp_command(
        binary,
        args,
        timeout,
        crate::commands::report::drain_subprocess_pipe,
    )
}

fn run_amp_thread_export(binary: &Path, id: &str, timeout: Duration) -> Result<Vec<u8>> {
    anyhow::ensure!(is_valid_thread_id(id), "invalid Amp thread id");
    let args = ["threads", "export", id];
    let id = id.to_owned();
    run_amp_command(binary, &args, timeout, |stdout| {
        export::drain_export(stdout, id)
    })?
}

fn check_amp_status(args: &[&str], status: std::process::ExitStatus, stderr: &[u8]) -> Result<()> {
    if !status.success() {
        let stderr = String::from_utf8_lossy(stderr);
        let detail = stderr
            .lines()
            .map(str::trim)
            .find(|line| !line.is_empty())
            .unwrap_or("no error output");
        anyhow::bail!(
            "`amp {}` exited with {}: {}",
            args.join(" "),
            status,
            detail
        );
    }
    Ok(())
}

/// Thread ids become file names, so only accept Amp's `T-<uuid>` shape.
fn is_valid_thread_id(id: &str) -> bool {
    id.len() > 2
        && id.starts_with("T-")
        && id[2..]
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

fn list_threads<F>(run: &F, deadline: Instant) -> Result<Vec<AmpThreadSummary>>
where
    F: Fn(&[&str], Duration) -> Result<Vec<u8>>,
{
    let limit = LIST_PAGE_SIZE.to_string();
    let mut threads = Vec::new();
    loop {
        let offset = threads.len().to_string();
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            anyhow::bail!("timed out while listing Amp threads");
        }
        let args = [
            "threads",
            "list",
            "--json",
            "--include-archived",
            "--limit",
            &limit,
            "--offset",
            &offset,
        ];
        let stdout = run(&args, remaining)?;
        let page: Vec<AmpThreadSummary> = serde_json::from_slice(&stdout)
            .context("`amp threads list --json` returned unexpected output")?;
        let page_len = page.len();
        threads.extend(page);
        if page_len < LIST_PAGE_SIZE {
            return Ok(threads);
        }
    }
}

fn snapshot_intact(cache_dir: &Path, index: &AmpSyncIndex) -> bool {
    let dir = threads_dir(cache_dir);
    index.complete
        && index.version == INDEX_VERSION
        && index
            .threads
            .keys()
            .all(|id| is_valid_thread_id(id) && dir.join(format!("{id}.json")).is_file())
}

// A staged map on an incomplete index is the publication journal. The
// thread stamps still name the last complete generation. Under sync.lock,
// roll any moved files back before another sync or an offline submit.
fn recover_publication(cache_dir: &Path, index: &mut AmpSyncIndex) -> Result<()> {
    if index.complete || index.staged.is_empty() {
        return Ok(());
    }
    let pending = cache_dir.join("pending");
    let published = threads_dir(cache_dir);
    for id in index.staged.keys() {
        anyhow::ensure!(is_valid_thread_id(id), "invalid staged Amp thread id");
        let file = format!("{id}.json");
        let backup = pending.join(format!("{id}.previous"));
        let next = pending.join(&file);
        let live = published.join(&file);
        if !next.exists() && live.is_file() && (backup.exists() || !index.threads.contains_key(id))
        {
            fs::rename(&live, next)?;
        }
        if backup.exists() {
            fs::rename(backup, live)?;
        }
    }
    index.complete = true;
    write_index(cache_dir, index)
}

/// Called only after the entire listing has been exported. The previous
/// projections stay recoverable until the new index is committed.
fn publish_staged(cache_dir: &Path, index: &mut AmpSyncIndex) -> Result<()> {
    let pending = cache_dir.join("pending");
    let published = threads_dir(cache_dir);
    for id in index.staged.keys() {
        let old = pending.join(format!("{id}.previous"));
        if old.try_exists()? {
            fs::remove_file(old)?;
        }
    }
    index.complete = false;
    index.interrupted = true;
    write_index(cache_dir, index)?;
    for id in index.staged.keys() {
        let file = format!("{id}.json");
        let live = published.join(&file);
        if live.try_exists()? {
            fs::rename(&live, pending.join(format!("{id}.previous")))?;
        }
        fs::rename(pending.join(file), live)?;
    }
    let staged = std::mem::take(&mut index.staged);
    index.threads.extend(staged.clone());
    index.complete = true;
    index.interrupted = false;
    write_index(cache_dir, index)?;
    for id in staged.keys() {
        let _ = fs::remove_file(pending.join(format!("{id}.previous")));
    }
    Ok(())
}

fn is_timeout(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<std::io::Error>()
        .is_some_and(|error| error.kind() == std::io::ErrorKind::TimedOut)
}

const AMP_LOCK_POLL_INTERVAL: Duration = Duration::from_millis(25);

fn lock_sync_transaction(file: std::fs::File, deadline: Instant) -> std::io::Result<std::fs::File> {
    loop {
        match file.try_lock_exclusive() {
            Ok(()) => return Ok(file),
            Err(error) if crate::commands::autosubmit::is_lock_contention(&error) => {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        "Amp sync transaction lock deadline elapsed",
                    ));
                }
                std::thread::sleep(remaining.min(AMP_LOCK_POLL_INTERVAL));
            }
            Err(error) => return Err(error),
        }
    }
}

/// Sync core with injectable Amp runners for listing threads and exporting
/// usage-only projections.
fn sync_amp_cache_with<F, E>(
    cache_dir: &Path,
    timeout: Duration,
    run: F,
    export: E,
) -> SyncAmpResult
where
    F: Fn(&[&str], Duration) -> Result<Vec<u8>> + Sync,
    E: Fn(&str, Duration) -> Result<Vec<u8>> + Sync,
{
    let deadline = Instant::now() + timeout;
    let mut result = SyncAmpResult::default();
    if let Err(error) = ensure_private_dir(cache_dir) {
        result.error = Some(format!("failed to create Amp cache directory: {error}"));
        return result;
    }
    // Atomic replacement protects individual files, not the index/thread
    // read-modify-write transaction. Keep this OS lock for the full sync.
    let lock_path = cache_dir.join("sync.lock");
    let _lock = match OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
        .and_then(|file| lock_sync_transaction(file, deadline))
    {
        Ok(lock) => lock,
        Err(error) => {
            result.error = Some(format!("failed to lock Amp sync transaction: {error}"));
            return result;
        }
    };
    let mut index = load_index(cache_dir);
    if let Err(error) = recover_publication(cache_dir, &mut index) {
        result.error = Some(format!("failed to recover Amp snapshot: {error}"));
        return result;
    }
    if index.complete && !snapshot_intact(cache_dir, &index) {
        // Do not let restoring a missing file revive the old marker if this
        // process is interrupted before it can finish a new full listing.
        index.complete = false;
        index.staged.clear();
        if let Err(error) = write_index(cache_dir, &index) {
            result.error = Some(format!(
                "failed to invalidate incomplete Amp snapshot: {error}"
            ));
            return result;
        }
    }
    if index.version != INDEX_VERSION {
        // Cached exports use an older projection. Clearing the map keeps
        // them pending until each is re-exported, even across a failed
        // listing or a timed-out sync.
        index.threads.clear();
        index.version = INDEX_VERSION;
    }
    index.last_attempt_at = Some(chrono::Utc::now().to_rfc3339());

    let finish = |index: &AmpSyncIndex, mut result: SyncAmpResult| {
        if let Err(error) =
            ensure_private_dir(cache_dir).and_then(|_| write_index(cache_dir, index))
        {
            result.complete = false;
            let message = format!("failed to write Amp sync index: {error}");
            result.error = Some(match result.error.take() {
                Some(existing) => format!("{existing}; {message}"),
                None => message,
            });
        }
        result
    };

    let threads = match list_threads(&run, deadline) {
        Ok(threads) => threads,
        Err(error) => {
            index.interrupted = Instant::now() >= deadline || is_timeout(&error);
            result.error = Some(format!("{error:#}"));
            return finish(&index, result);
        }
    };
    result.synced = true;
    result.listed = threads.len();

    let threads_dir = threads_dir(cache_dir);
    let invalid_ids: Vec<String> = threads
        .iter()
        .filter(|thread| !is_valid_thread_id(&thread.id))
        .map(|thread| thread.id.clone())
        .collect();
    // Keep first-sync progress visible locally. Once there is a complete
    // snapshot, do not replace any part of it with an unfinished refresh.
    let export_dir = if index.complete {
        cache_dir.join("pending")
    } else {
        threads_dir.clone()
    };
    if let Err(error) =
        ensure_private_dir(&threads_dir).and_then(|_| ensure_private_dir(&export_dir))
    {
        result.error = Some(format!("failed to create Amp cache directory: {error}"));
        return finish(&index, result);
    }
    let mut pending = Vec::new();
    let mut ready = BTreeMap::new();
    let mut listed = std::collections::HashSet::new();
    for thread in threads
        .into_iter()
        .filter(|thread| is_valid_thread_id(&thread.id))
    {
        if !listed.insert(thread.id.clone()) {
            // The listing moved during pagination. Two revisions must never
            // race for the same staging path or certify a skipped page.
            result.error = Some("Amp listed a thread twice; retry the sync".to_owned());
            result.failed = 1;
            return finish(&index, result);
        }
        let name = format!("{}.json", thread.id);
        if index.threads.get(&thread.id) == Some(&thread.updated)
            && threads_dir.join(&name).is_file()
        {
            result.unchanged += 1;
        } else if index.staged.get(&thread.id) == Some(&thread.updated)
            && export_dir.join(&name).is_file()
        {
            result.unchanged += 1;
            ready.insert(thread.id, thread.updated);
        } else {
            pending.push(thread);
        }
    }
    // Forget obsolete revisions before overwriting a staging path: even a
    // process interruption must not let the old stamp validate new bytes.
    if ready != index.staged {
        index.staged = ready;
        if let Err(error) = write_index(cache_dir, &index) {
            result.error = Some(format!("failed to update Amp sync index: {error}"));
            return result;
        }
    }

    let next = AtomicUsize::new(0);
    let timed_out = AtomicUsize::new(0);
    let exported: Mutex<Vec<(String, String)>> = Mutex::new(Vec::new());
    let failures: Mutex<Vec<String>> = Mutex::new(Vec::new());
    std::thread::scope(|scope| {
        for _ in 0..pending.len().min(MAX_CONCURRENT_EXPORTS) {
            scope.spawn(|| {
                while let Some(thread) = pending.get(next.fetch_add(1, Ordering::Relaxed)) {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        timed_out.fetch_add(1, Ordering::Relaxed);
                        continue;
                    }
                    let outcome = export(&thread.id, remaining).and_then(|bytes| {
                        let path = export_dir.join(format!("{}.json", thread.id));
                        crate::commands::usage::helpers::atomic_write_secret(&path, &bytes)
                            .with_context(|| format!("failed to write {}", path.display()))
                    });
                    match outcome {
                        Ok(()) => exported
                            .lock()
                            .unwrap()
                            .push((thread.id.clone(), thread.updated.clone())),
                        // Cut off by the sync deadline: retry next run, not a failure.
                        Err(error) if Instant::now() >= deadline || is_timeout(&error) => {
                            timed_out.fetch_add(1, Ordering::Relaxed);
                        }
                        Err(error) => failures
                            .lock()
                            .unwrap()
                            .push(format!("{}: {error:#}", thread.id)),
                    }
                }
            });
        }
    });

    let exported = exported.into_inner().unwrap();
    let failures = failures.into_inner().unwrap();
    result.exported = exported.len();
    result.failed = failures.len() + invalid_ids.len();
    result.remaining = timed_out.into_inner();
    result.complete = result.failed == 0 && result.remaining == 0;
    index.interrupted = result.remaining > 0;
    let mut problems = Vec::new();
    if index.complete {
        index.staged.extend(exported);
        if result.complete && !index.staged.is_empty() {
            if let Err(error) = publish_staged(cache_dir, &mut index) {
                result.complete = false;
                let mut message = format!("failed to publish Amp exports: {error}");
                if let Err(recovery) = recover_publication(cache_dir, &mut load_index(cache_dir)) {
                    message.push_str(&format!("; recovery failed: {recovery}"));
                }
                result.error = Some(message);
            }
            return result;
        }
    } else {
        index.threads.extend(exported);
        if result.complete {
            index.threads.retain(|id, _| {
                is_valid_thread_id(id) && threads_dir.join(format!("{id}.json")).is_file()
            });
        }
        index.complete = result.complete;
    }
    if let Some(first) = invalid_ids.first() {
        problems.push(format!(
            "{} thread(s) had invalid ids (first: {first})",
            invalid_ids.len()
        ));
    }
    if let Some(first) = failures.first() {
        problems.push(format!(
            "{} thread export(s) failed (first: {first})",
            failures.len()
        ));
    }
    if result.remaining > 0 {
        problems.push(format!(
            "timed out after {}s with {} thread(s) left; run `tokscale amp sync` again to continue",
            timeout.as_secs(),
            result.remaining
        ));
    }
    if !problems.is_empty() {
        result.error = Some(problems.join("; "));
    }
    finish(&index, result)
}

fn sync_amp_cache(timeout: Duration) -> SyncAmpResult {
    let Some(binary) = find_amp_binary() else {
        return SyncAmpResult {
            error: Some(
                "Amp CLI not found. Install it from https://ampcode.com and run `amp login`."
                    .to_string(),
            ),
            ..SyncAmpResult::default()
        };
    };
    sync_amp_cache_with(
        &get_amp_cache_dir(),
        timeout,
        |args, timeout| run_amp(&binary, args, timeout),
        |id, timeout| run_amp_thread_export(&binary, id, timeout),
    )
}

/// True when no sync attempt is recorded within [`AMP_AUTO_SYNC_FRESHNESS`].
fn auto_sync_is_due(index: &AmpSyncIndex) -> bool {
    let Some(last_attempt) = index.last_attempt_at.as_ref() else {
        return true;
    };
    let Ok(last_attempt) = chrono::DateTime::parse_from_rfc3339(last_attempt) else {
        return true;
    };
    let age = chrono::Utc::now().signed_duration_since(last_attempt);
    // A future timestamp (clock skew) counts as fresh rather than re-syncing
    // on every run while the clock recovers.
    age.to_std().is_ok_and(|age| age >= AMP_AUTO_SYNC_FRESHNESS)
}

fn has_cached_threads(cache_dir: &Path) -> bool {
    fs::read_dir(threads_dir(cache_dir)).is_ok_and(|mut entries| {
        entries.any(|entry| {
            entry.is_ok_and(|entry| {
                let name = entry.file_name();
                let name = name.to_string_lossy();
                name.starts_with("T-") && name.ends_with(".json")
            })
        })
    })
}

fn snapshot_for_submit(cache_dir: &Path) -> Option<fs::File> {
    let lock = fs::File::open(cache_dir.join("sync.lock")).ok()?;
    FileExt::try_lock_shared(&lock).ok()?;
    snapshot_intact(cache_dir, &load_index(cache_dir)).then_some(lock)
}

fn refresh_if_due(cache_dir: &Path, submit: bool) -> Option<String> {
    let index = load_index(cache_dir);
    if !index.complete && !index.staged.is_empty() {
        let recovery = || -> Result<()> {
            let lock = OpenOptions::new()
                .write(true)
                .open(cache_dir.join("sync.lock"))?;
            lock.try_lock_exclusive()?;
            recover_publication(cache_dir, &mut load_index(cache_dir))
        };
        if let Err(error) = recovery() {
            return Some(format!("  Amp snapshot recovery unavailable: {error}"));
        }
    }
    if tokscale_core::network::is_offline()
        || find_amp_binary().is_none()
        || !(auto_sync_is_due(&index) || (submit && index.interrupted))
    {
        return None;
    }
    let had_cache = has_cached_threads(cache_dir);
    let result = sync_amp_cache(if submit {
        AMP_SYNC_DEFAULT_TIMEOUT
    } else {
        AMP_AUTO_SYNC_TIMEOUT
    });
    result.error.map(|error| {
        let prefix = if result.synced {
            "Amp sync warning"
        } else if had_cache {
            "Amp sync failed; using cached data"
        } else {
            "Amp sync failed"
        };
        format!("  {prefix}: {error}")
    })
}

pub fn auto_sync_status() -> AutoSyncAmpResult {
    let cache_dir = get_amp_cache_dir();
    let mut warning = refresh_if_due(&cache_dir, true);
    let snapshot = snapshot_for_submit(&cache_dir);
    if let (Some(warning), Some(_)) = (&mut warning, &snapshot) {
        warning.push_str("; using the last complete Amp snapshot");
    }
    AutoSyncAmpResult { warning, snapshot }
}

pub fn auto_sync() -> Option<String> {
    refresh_if_due(&get_amp_cache_dir(), false)
}

fn manual_sync_completion(result: &SyncAmpResult) -> Result<()> {
    if !result.synced {
        anyhow::bail!(
            "Amp sync failed: {}",
            result.error.as_deref().unwrap_or("unknown error")
        );
    }
    if let Some(error) = &result.error {
        anyhow::bail!("Amp sync completed with errors: {error}");
    }
    if result.failed != 0 || result.remaining != 0 {
        anyhow::bail!(
            "Amp sync completed incompletely: {} failed, {} remaining",
            result.failed,
            result.remaining
        );
    }
    Ok(())
}

pub fn run_amp_sync(json: bool, timeout_secs: Option<u64>) -> Result<()> {
    let timeout = timeout_secs
        .map(Duration::from_secs)
        .unwrap_or(AMP_SYNC_DEFAULT_TIMEOUT);
    let result = sync_amp_cache(timeout);
    if json {
        println!("{}", serde_json::to_string_pretty(&result)?);
    } else if result.synced {
        println!(
            "{}",
            format!(
                "  Amp: exported {} thread(s), {} unchanged ({} listed)",
                result.exported, result.unchanged, result.listed
            )
            .green()
        );
        if let Some(error) = &result.error {
            eprintln!("{}", format!("  Amp sync warning: {error}").yellow());
        }
    }
    manual_sync_completion(&result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;
    use std::collections::HashMap;

    fn summary(id: &str, updated: &str) -> Value {
        serde_json::json!({ "id": id, "title": "t", "updated": updated, "messageCount": 2 })
    }

    fn export(id: &str) -> Vec<u8> {
        serde_json::json!({
            "id": id,
            "created": 1_791_882_483_264_i64,
            "title": "secret title",
            "messages": [
                { "role": "user", "messageId": 1, "usage": null, "content": [{ "text": "secret prompt" }] },
                {
                    "role": "assistant",
                    "messageId": 2,
                    "content": [{ "text": "secret answer" }],
                    "usage": { "model": "claude-sonnet-4-0", "timestamp": "2026-04-04T12:00:00Z", "inputTokens": 1 }
                }
            ]
        })
        .to_string()
        .into_bytes()
    }

    /// Fake `amp` runner: one list page plus per-thread export results.
    /// Records every exported id.
    struct FakeAmp {
        list: Vec<Value>,
        failing: Vec<&'static str>,
        timed_out: Vec<&'static str>,
        exported: Mutex<Vec<String>>,
    }

    impl FakeAmp {
        fn new(list: Vec<Value>) -> Self {
            Self {
                list,
                failing: Vec::new(),
                timed_out: Vec::new(),
                exported: Mutex::new(Vec::new()),
            }
        }

        fn run(&self, args: &[&str], _timeout: Duration) -> Result<Vec<u8>> {
            match args {
                ["threads", "list", ..] => Ok(serde_json::to_vec(&self.list)?),
                ["threads", "export", id] => {
                    self.exported.lock().unwrap().push(id.to_string());
                    if self.failing.contains(id) {
                        anyhow::bail!("export exploded");
                    }
                    if self.timed_out.contains(id) {
                        return Err(std::io::Error::from(std::io::ErrorKind::TimedOut).into());
                    }
                    Ok(export(id))
                }
                other => anyhow::bail!("unexpected args {other:?}"),
            }
        }

        fn exported(&self) -> Vec<String> {
            let mut ids = self.exported.lock().unwrap().clone();
            ids.sort();
            ids
        }
    }

    fn sync(cache: &Path, fake: &FakeAmp) -> SyncAmpResult {
        sync_amp_cache_with(
            cache,
            AMP_SYNC_DEFAULT_TIMEOUT,
            |args, timeout| fake.run(args, timeout),
            |id, timeout| {
                let bytes = fake.run(&["threads", "export", id], timeout)?;
                export::project_export(bytes.as_slice(), id)
            },
        )
    }

    fn index_threads(cache: &Path) -> HashMap<String, String> {
        load_index(cache).threads.into_iter().collect()
    }

    #[test]
    fn incremental_sync_exports_only_new_or_updated_threads() {
        let temp = tempfile::TempDir::new().unwrap();
        let cache = temp.path();

        let first = FakeAmp::new(vec![summary("T-a", "1"), summary("T-b", "1")]);
        let result = sync(cache, &first);
        assert!(result.synced && result.error.is_none(), "{result:?}");
        assert_eq!(first.exported(), vec!["T-a", "T-b"]);

        // T-a unchanged, T-b updated, T-c new.
        let second = FakeAmp::new(vec![
            summary("T-a", "1"),
            summary("T-b", "2"),
            summary("T-c", "1"),
        ]);
        let result = sync(cache, &second);
        assert_eq!(second.exported(), vec!["T-b", "T-c"]);
        assert_eq!((result.exported, result.unchanged), (2, 1));
        assert_eq!(
            index_threads(cache),
            HashMap::from([
                ("T-a".to_string(), "1".to_string()),
                ("T-b".to_string(), "2".to_string()),
                ("T-c".to_string(), "1".to_string()),
            ])
        );
    }

    #[test]
    fn failed_export_does_not_stop_others_and_is_retried_next_sync() {
        let temp = tempfile::TempDir::new().unwrap();
        let cache = temp.path();

        let mut fake = FakeAmp::new(vec![
            summary("T-a", "1"),
            summary("T-bad", "1"),
            summary("T-c", "1"),
        ]);
        fake.failing = vec!["T-bad"];
        let result = sync(cache, &fake);
        assert!(result.synced);
        assert!(!result.complete);
        assert!(!load_index(cache).complete);
        assert_eq!((result.exported, result.failed), (2, 1));
        assert!(result.error.as_deref().unwrap().contains("T-bad"));
        assert!(threads_dir(cache).join("T-a.json").is_file());
        assert!(threads_dir(cache).join("T-c.json").is_file());
        assert!(!threads_dir(cache).join("T-bad.json").exists());
        assert!(!index_threads(cache).contains_key("T-bad"));

        let retry = FakeAmp::new(vec![
            summary("T-a", "1"),
            summary("T-bad", "1"),
            summary("T-c", "1"),
        ]);
        let result = sync(cache, &retry);
        assert!(result.complete);
        assert!(load_index(cache).complete);
        assert_eq!(retry.exported(), vec!["T-bad"]);
    }

    #[test]
    fn interrupted_refresh_keeps_serving_the_previous_snapshot_and_resumes() {
        let temp = tempfile::TempDir::new().unwrap();
        let cache = temp.path();
        let initial = vec![summary("T-a", "1"), summary("T-b", "1")];
        assert!(sync(cache, &FakeAmp::new(initial)).complete);
        let published = index_threads(cache);
        let changed = vec![
            summary("T-a", "2"),
            summary("T-b", "2"),
            summary("T-c", "1"),
        ];
        let mut interrupted = FakeAmp::new(changed.clone());
        interrupted.timed_out.push("T-b");
        let result = sync(cache, &interrupted);
        assert!(!result.complete);
        assert!(load_index(cache).complete);
        assert_eq!(index_threads(cache), published);
        assert!(!threads_dir(cache).join("T-c.json").exists());
        assert_eq!(
            (result.exported, result.remaining, result.failed),
            (2, 1, 0)
        );

        let retry = FakeAmp::new(changed);
        assert!(sync(cache, &retry).complete);
        assert_eq!(retry.exported(), ["T-b"]);
        assert!(threads_dir(cache).join("T-c.json").is_file());
        assert_eq!(index_threads(cache)["T-a"], "2");
        assert_eq!(index_threads(cache)["T-b"], "2");
    }

    #[test]
    fn interrupted_publication_restores_both_old_and_new_thread_paths() {
        let temp = tempfile::TempDir::new().unwrap();
        let cache = temp.path();
        let live = threads_dir(cache);
        let pending = cache.join("pending");
        assert!(sync(cache, &FakeAmp::new(vec![summary("T-a", "1")])).complete);
        let old = fs::read(live.join("T-a.json")).unwrap();
        fs::create_dir(&pending).unwrap();
        let mut index = load_index(cache);
        index.complete = false;
        index.interrupted = true;
        for id in ["T-a", "T-b", "T-c"] {
            index.staged.insert(id.to_string(), "2".to_string());
        }
        write_index(cache, &index).unwrap();
        fs::rename(live.join("T-a.json"), pending.join("T-a.previous")).unwrap();
        fs::write(live.join("T-a.json"), b"new-a").unwrap();
        fs::write(live.join("T-b.json"), b"new-b").unwrap();
        fs::write(pending.join("T-c.json"), b"new-c").unwrap();
        assert!(snapshot_for_submit(cache).is_none());

        recover_publication(cache, &mut load_index(cache)).unwrap();
        assert!(snapshot_for_submit(cache).is_some());
        assert_eq!(fs::read(live.join("T-a.json")).unwrap(), old);
        assert!(!live.join("T-b.json").exists());
        assert_eq!(fs::read(pending.join("T-a.json")).unwrap(), b"new-a");
        assert_eq!(fs::read(pending.join("T-b.json")).unwrap(), b"new-b");
        assert_eq!(fs::read(pending.join("T-c.json")).unwrap(), b"new-c");
        assert!(load_index(cache).interrupted);
    }

    #[test]
    fn staged_exports_are_reused_only_for_matching_revisions() {
        let temp = tempfile::TempDir::new().unwrap();
        let cache = temp.path();
        assert!(sync(cache, &FakeAmp::new(vec![summary("T-a", "1")])).complete);
        let mut failed = FakeAmp::new(vec![summary("T-a", "2"), summary("T-b", "1")]);
        failed.failing.push("T-b");
        assert!(!sync(cache, &failed).complete);
        assert!(load_index(cache).complete);
        let retry = FakeAmp::new(vec![summary("T-a", "3"), summary("T-b", "1")]);
        assert!(sync(cache, &retry).complete);
        assert_eq!(retry.exported(), ["T-a", "T-b"]);
        assert_eq!(index_threads(cache)["T-a"], "3");
    }

    #[test]
    fn empty_or_failed_listing_keeps_existing_cache() {
        let temp = tempfile::TempDir::new().unwrap();
        let cache = temp.path();
        sync(cache, &FakeAmp::new(vec![summary("T-a", "1")]));

        let result = sync(cache, &FakeAmp::new(Vec::new()));
        assert!(result.synced);
        assert!(threads_dir(cache).join("T-a.json").is_file());
        assert!(index_threads(cache).contains_key("T-a"));

        let result = sync_amp_cache_with(
            cache,
            AMP_SYNC_DEFAULT_TIMEOUT,
            |_, _| anyhow::bail!("not logged in"),
            |_, _| unreachable!("listing failed"),
        );
        assert!(!result.synced);
        assert!(result.error.as_deref().unwrap().contains("not logged in"));
        assert!(load_index(cache).complete);
        assert!(threads_dir(cache).join("T-a.json").is_file());
        assert!(index_threads(cache).contains_key("T-a"));
    }

    #[test]
    fn projection_change_re_exports_every_thread_after_a_failed_listing() {
        let temp = tempfile::TempDir::new().unwrap();
        let cache = temp.path();
        sync(cache, &FakeAmp::new(vec![summary("T-a", "1")]));
        let mut index = load_index(cache);
        index.version = INDEX_VERSION - 1;
        write_index(cache, &index).unwrap();

        let result = sync_amp_cache_with(
            cache,
            AMP_SYNC_DEFAULT_TIMEOUT,
            |_, _| anyhow::bail!("offline"),
            |_, _| unreachable!("listing failed"),
        );
        assert!(!result.synced);

        let fake = FakeAmp::new(vec![summary("T-a", "1")]);
        sync(cache, &fake);
        assert_eq!(fake.exported(), vec!["T-a"]);
    }

    #[test]
    fn cached_thread_keeps_usage_and_drops_conversation_content() {
        let temp = tempfile::TempDir::new().unwrap();
        let cache = temp.path();
        sync(cache, &FakeAmp::new(vec![summary("T-a", "1")]));

        let cached = fs::read_to_string(threads_dir(cache).join("T-a.json")).unwrap();
        assert!(!cached.contains("secret"), "{cached}");
        let cached: Value = serde_json::from_str(&cached).unwrap();
        assert_eq!(cached["id"], "T-a");
        assert_eq!(cached["created"], 1_791_882_483_264_i64);
        assert_eq!(cached["messages"].as_array().unwrap().len(), 1);
        assert_eq!(
            cached["messages"][0]["usage"]["timestamp"],
            "2026-04-04T12:00:00Z"
        );
    }

    #[test]
    fn listing_paginates_until_a_short_page() {
        let temp = tempfile::TempDir::new().unwrap();
        let offsets = Mutex::new(Vec::new());
        let result = sync_amp_cache_with(
            temp.path(),
            AMP_SYNC_DEFAULT_TIMEOUT,
            |args, _| match args {
                ["threads", "list", .., "--offset", offset] => {
                    let offset: usize = offset.parse()?;
                    offsets.lock().unwrap().push(offset);
                    let count = if offset == 0 { LIST_PAGE_SIZE } else { 3 };
                    let page: Vec<Value> = (offset..offset + count)
                        .map(|i| summary(&format!("T-{i}"), "1"))
                        .collect();
                    Ok(serde_json::to_vec(&page)?)
                }
                other => anyhow::bail!("unexpected args {other:?}"),
            },
            |id, _| export::project_export(export(id).as_slice(), id),
        );
        assert_eq!(*offsets.lock().unwrap(), vec![0, LIST_PAGE_SIZE]);
        assert_eq!(result.listed, LIST_PAGE_SIZE + 3);
        assert_eq!(result.exported, LIST_PAGE_SIZE + 3);
    }

    #[test]
    fn rejects_thread_ids_that_are_not_safe_file_names() {
        assert!(is_valid_thread_id("T-01a13484-d595-75dc-8b07-5dcca2bef897"));
        assert!(!is_valid_thread_id("T-../../etc/passwd"));
        assert!(!is_valid_thread_id("T-"));
        assert!(!is_valid_thread_id("thread-1"));
    }

    #[test]
    fn invalid_listed_thread_makes_the_cache_incomplete() {
        let temp = tempfile::TempDir::new().unwrap();
        let fake = FakeAmp::new(vec![summary("T-valid", "1"), summary("bad/id", "1")]);

        let result = sync(temp.path(), &fake);

        assert!(result.synced);
        assert!(!result.complete);
        assert_eq!(result.failed, 1);
        assert_eq!(
            result.error.as_deref(),
            Some("1 thread(s) had invalid ids (first: bad/id)")
        );
        assert!(!load_index(temp.path()).complete);
    }

    #[test]
    fn full_history_requires_a_successfully_completed_listing() {
        assert!(!AutoSyncAmpResult::default().allows_full_history());
        let temp = tempfile::TempDir::new().unwrap();
        let cache = temp.path();
        let fake = FakeAmp::new(vec![summary("T-a", "1")]);
        assert!(sync(cache, &fake).complete);
        let snapshot = snapshot_for_submit(cache).unwrap();
        let writer = OpenOptions::new()
            .write(true)
            .open(cache.join("sync.lock"))
            .unwrap();
        assert!(writer.try_lock_exclusive().is_err());
        drop(snapshot);
        writer.try_lock_exclusive().unwrap();
        assert!(snapshot_for_submit(cache).is_none());
        drop(writer);
        fs::remove_file(threads_dir(cache).join("T-a.json")).unwrap();
        assert!(snapshot_for_submit(cache).is_none());
    }

    #[test]
    fn manual_sync_rejects_partial_export_results() {
        let result = SyncAmpResult {
            synced: true,
            failed: 1,
            ..SyncAmpResult::default()
        };
        assert!(manual_sync_completion(&result).is_err());
        let result = SyncAmpResult {
            synced: true,
            remaining: 1,
            ..SyncAmpResult::default()
        };
        assert!(manual_sync_completion(&result).is_err());
        let result = SyncAmpResult {
            synced: true,
            error: Some("index write failed".to_string()),
            ..SyncAmpResult::default()
        };
        assert!(manual_sync_completion(&result).is_err());
        assert!(manual_sync_completion(&SyncAmpResult {
            synced: true,
            ..SyncAmpResult::default()
        })
        .is_ok());
    }

    #[test]
    fn sync_transaction_lock_stops_at_the_command_deadline() {
        let temp = tempfile::TempDir::new().unwrap();
        ensure_private_dir(temp.path()).unwrap();
        let path = temp.path().join("sync.lock");
        let first = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)
            .unwrap();
        first.lock_exclusive().unwrap();
        let second = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();

        let error =
            lock_sync_transaction(second, Instant::now() + Duration::from_millis(20)).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);
        assert!(error.to_string().contains("deadline"));
    }
}

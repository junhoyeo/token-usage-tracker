//! Factory `auth.v2` credential decryption and WorkOS token refresh.
//!
//! Droid (the Factory CLI) stores user session credentials in `~/.factory` as
//! AES-256-GCM encrypted blobs. The on-disk format is three base64 segments
//! joined by colons: `iv(16):tag(16):ciphertext`. The 32-byte key lives in one
//! of several backends:
//!
//! - `auth.v2.key` — base64 key file next to `auth.v2.file` ("file" backend)
//! - macOS login keychain — service `Factory CLI`, account
//!   `auth-encryption-key-security-cli`, used for `auth.v2.loginkeychain`
//!
//! The decrypted plaintext is JSON with `access_token` (a WorkOS JWT),
//! `refresh_token`, `active_organization_id`, and user metadata. Access tokens
//! live roughly a day. WorkOS rotates refresh tokens on every use (30 second
//! replay grace period), so a refresh MUST persist the rotated pair back into
//! the canonical blob Droid reads or the next Droid refresh would fail.

use aes::Aes256;
use aes_gcm::aead::consts::U16;
use aes_gcm::aead::{Aead, KeyInit};
use aes_gcm::{AesGcm, Nonce};

/// Droid encrypts auth.v2 with a 16-byte IV rather than the 96-bit GCM
/// default, so the generic `AesGcm` type is needed over the `Aes256Gcm` alias.
type Aes256Gcm16 = AesGcm<Aes256, U16>;
use anyhow::{anyhow, Context, Result};
use base64::engine::general_purpose::STANDARD as B64;
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64URL;
use base64::Engine;
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

#[cfg(target_os = "macos")]
const KEYCHAIN_SERVICE: &str = "Factory CLI";
#[cfg(target_os = "macos")]
const KEYCHAIN_ACCOUNT: &str = "auth-encryption-key-security-cli";
#[cfg(target_os = "macos")]
const KEYCHAIN_LOOKUP_TIMEOUT: Duration = Duration::from_secs(1);
#[cfg(target_os = "macos")]
const KEYCHAIN_STDOUT_LIMIT: u64 = 128;
/// Refresh a few minutes early so a token never expires mid-run.
const EXPIRY_MARGIN_SECS: i64 = 300;
const WORKOS_AUTHENTICATE_URL: &str = "https://api.workos.com/user_management/authenticate";
const HTTP_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthBackend {
    File,
    LoginKeychain,
}

impl AuthBackend {
    fn blob_name(self) -> &'static str {
        match self {
            AuthBackend::File => "auth.v2.file",
            AuthBackend::LoginKeychain => "auth.v2.loginkeychain",
        }
    }
}

/// Decrypted auth.v2 state. Retains everything needed for a lossless
/// write-back after a WorkOS refresh rotates the tokens.
#[derive(Clone)]
pub struct AuthV2 {
    pub access_token: String,
    pub refresh_token: Option<String>,
    pub user_id: Option<String>,
    pub organization_id: Option<String>,
    pub expires_at: Option<i64>,
    pub backend: AuthBackend,
    /// Canonical blob path this session belongs to. When the plaintext was
    /// loaded from a recovery copy this still points at Droid's real blob, so
    /// rotated credentials are installed where Droid reads them.
    blob_path: PathBuf,
    key: [u8; 32],
    plaintext: Value,
    /// Bytes of the verified canonical destination, even when the token is
    /// from a recovery copy. Write-back compares against this snapshot so a
    /// concurrent Droid rotation or logout wins.
    source_bytes: Vec<u8>,
}

/// Tokens, the encryption key and the decrypted plaintext are secret; only
/// non-secret metadata may ever end up in logs or panic messages.
impl std::fmt::Debug for AuthV2 {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AuthV2")
            .field("access_token", &"<redacted>")
            .field(
                "refresh_token",
                &self.refresh_token.as_ref().map(|_| "<redacted>"),
            )
            .field("user_id", &self.user_id)
            .field("organization_id", &self.organization_id)
            .field("expires_at", &self.expires_at)
            .field("backend", &self.backend)
            .field("blob_path", &self.blob_path)
            .field("key", &"<redacted>")
            .field("plaintext", &"<redacted>")
            .field("source_bytes", &"<redacted>")
            .finish()
    }
}

impl AuthV2 {
    pub fn needs_refresh(&self, now: i64) -> bool {
        match self.expires_at {
            Some(exp) => exp <= now + EXPIRY_MARGIN_SECS,
            // Unknown expiry: assume usable, some tokens are not JWTs.
            None => false,
        }
    }

    fn checked_active_scope(&self) -> Option<(&str, Option<&str>)> {
        let user = self.user_id.as_deref().filter(|id| !id.trim().is_empty())?;
        // An explicit cleared org can mean a switch to personal scope. Do not
        // replace it with the previous org from the token.
        let org = match self.plaintext.get("active_organization_id") {
            None => self.organization_id.as_deref(),
            Some(Value::String(org)) if !org.trim().is_empty() => Some(org.as_str()),
            Some(Value::Null | Value::String(_)) if jwt_claims(&self.access_token).2.is_none() => {
                None
            }
            Some(_) => return None,
        };
        Some((user, org))
    }

    fn concordant_scope(&self) -> Option<(&str, Option<&str>)> {
        let scope = self.checked_active_scope()?;
        let (_, user, org, _) = jwt_claims(&self.access_token);
        (user.as_deref() == Some(scope.0) && org.as_deref() == scope.1).then_some(scope)
    }

    pub(crate) fn token_matches_active_organization(&self) -> bool {
        self.concordant_scope().is_some()
    }

    fn has_same_scope(&self, other: &Self) -> bool {
        self.user_id == other.user_id && self.organization_id == other.organization_id
    }
}

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Split the `b64(iv):b64(tag):b64(ciphertext)` blob format.
fn parse_blob(content: &str) -> Result<([u8; 16], [u8; 16], Vec<u8>)> {
    let mut parts = content.trim().split(':');
    let decode16 = |part: Option<&str>, what: &str| -> Result<[u8; 16]> {
        let raw = B64
            .decode(part.ok_or_else(|| anyhow!("auth.v2 blob missing {what} segment"))?)
            .with_context(|| format!("auth.v2 blob {what} segment is not valid base64"))?;
        raw.try_into().map_err(|v: Vec<u8>| {
            anyhow!("auth.v2 blob {what} segment is {} bytes, want 16", v.len())
        })
    };
    let iv = decode16(parts.next(), "iv")?;
    let tag = decode16(parts.next(), "tag")?;
    let ct = B64
        .decode(
            parts
                .next()
                .ok_or_else(|| anyhow!("auth.v2 blob missing ciphertext segment"))?,
        )
        .context("auth.v2 blob ciphertext is not valid base64")?;
    if parts.next().is_some() {
        return Err(anyhow!("auth.v2 blob has more than three segments"));
    }
    Ok((iv, tag, ct))
}

fn decrypt(key: &[u8; 32], iv: &[u8; 16], tag: &[u8; 16], ciphertext: &[u8]) -> Result<Vec<u8>> {
    let cipher = Aes256Gcm16::new(key.into());
    // aes-gcm 0.10 expects the tag appended to the ciphertext.
    let mut combined = ciphertext.to_vec();
    combined.extend_from_slice(tag);
    cipher
        .decrypt(Nonce::from_slice(iv), combined.as_ref())
        .map_err(|_| anyhow!("auth.v2 decryption failed (wrong key or corrupted blob)"))
}

pub(crate) fn encrypt(key: &[u8; 32], plaintext: &[u8]) -> Result<String> {
    use aes_gcm::aead::rand_core::RngCore;
    let mut iv = [0u8; 16];
    aes_gcm::aead::OsRng.fill_bytes(&mut iv);
    let cipher = Aes256Gcm16::new(key.into());
    let combined = cipher
        .encrypt(Nonce::from_slice(&iv), plaintext)
        .map_err(|_| anyhow!("auth.v2 encryption failed"))?;
    // aes-gcm appends the 16-byte tag to the ciphertext; split it back out.
    let split = combined.len() - 16;
    let (ct, tag) = combined.split_at(split);
    Ok(format!(
        "{}:{}:{}",
        B64.encode(iv),
        B64.encode(tag),
        B64.encode(ct)
    ))
}

/// Decode the payload of a JWT without verifying the signature. The token is
/// the user's own credential read from disk; the server remains the authority.
fn jwt_payload(token: &str) -> Option<Value> {
    let payload = token.split('.').nth(1)?;
    let raw = B64URL.decode(payload).ok()?;
    serde_json::from_slice(&raw).ok()
}

fn jwt_claims(token: &str) -> (Option<i64>, Option<String>, Option<String>, Option<String>) {
    let payload = match jwt_payload(token) {
        Some(payload) => payload,
        None => return (None, None, None, None),
    };
    let exp = payload.get("exp").and_then(Value::as_i64);
    let sub = payload
        .get("sub")
        .and_then(Value::as_str)
        .map(str::to_string);
    let org = payload
        .get("org_id")
        .and_then(Value::as_str)
        .map(str::to_string);
    let client_id = payload
        .get("client_id")
        .and_then(Value::as_str)
        .map(str::to_string);
    (exp, sub, org, client_id)
}

fn parse_plaintext(bytes: &[u8]) -> Result<Value> {
    let value: Value = serde_json::from_slice(bytes).context("auth.v2 plaintext is not JSON")?;
    if value.get("access_token").and_then(Value::as_str).is_none() {
        return Err(anyhow!("auth.v2 plaintext has no access_token"));
    }
    Ok(value)
}

fn load_key_file(path: &Path) -> Result<[u8; 32]> {
    let content = std::fs::read_to_string(path).context("reading auth.v2.key")?;
    let raw = B64
        .decode(content.trim())
        .context("auth.v2.key is not valid base64")?;
    raw.try_into()
        .map_err(|v: Vec<u8>| anyhow!("auth.v2.key is {} bytes, want 32", v.len()))
}

/// Read the blob encryption key from the macOS login keychain through the
/// `security` CLI (the same mechanism Droid itself uses).
#[cfg(target_os = "macos")]
fn load_keychain_key() -> Result<[u8; 32]> {
    run_keychain_lookup(
        std::process::Command::new("/usr/bin/security").args([
            "find-generic-password",
            "-s",
            KEYCHAIN_SERVICE,
            "-a",
            KEYCHAIN_ACCOUNT,
            "-w",
        ]),
        KEYCHAIN_LOOKUP_TIMEOUT,
    )
}

#[cfg(target_os = "macos")]
fn run_keychain_lookup(command: &mut std::process::Command, timeout: Duration) -> Result<[u8; 32]> {
    use std::io::Read;
    use std::os::fd::AsRawFd;
    use std::process::Stdio;
    use std::time::Instant;

    let deadline = Instant::now() + timeout;
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .context("running security CLI")?;

    // The expected key is one short line and fits in the pipe. Wait for the
    // child first, with a deadline even if it stalls writing excess output.
    let status = (|| loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(anyhow!("Factory keychain lookup timed out"));
        }
        if let Some(status) = child.try_wait().context("waiting for security CLI")? {
            return Ok(status);
        }
        std::thread::sleep(remaining.min(Duration::from_millis(10)));
    })();
    let status = match status {
        Ok(status) => status,
        Err(err) => {
            // The child may have exited between the last poll and kill. Reap
            // it either way; never send a pending lookup to the background.
            let _ = child.kill();
            child.wait().context("reaping security CLI")?;
            return Err(err);
        }
    };
    if !status.success() {
        return Err(anyhow!(
            "login keychain has no Factory CLI encryption key entry"
        ));
    }

    let stdout = child
        .stdout
        .take()
        .context("capturing security CLI output")?;
    let fd = stdout.as_raw_fd();
    // Do not block even if another process kept the write end of stdout open.
    // `read_to_string` then returns WouldBlock rather than accepting partial output.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags == -1 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } == -1 {
        return Err(std::io::Error::last_os_error())
            .context("setting security CLI stdout nonblocking");
    }
    let mut output = String::new();
    stdout
        .take(KEYCHAIN_STDOUT_LIMIT + 1)
        .read_to_string(&mut output)
        .context("reading security CLI output")?;
    if output.len() as u64 > KEYCHAIN_STDOUT_LIMIT {
        return Err(anyhow!(
            "security CLI output exceeded the Factory keychain limit"
        ));
    }
    let raw = B64
        .decode(output.trim())
        .map_err(|_| anyhow!("keychain encryption key is not valid base64"))?;
    raw.try_into()
        .map_err(|v: Vec<u8>| anyhow!("keychain encryption key is {} bytes, want 32", v.len()))
}

#[cfg(not(target_os = "macos"))]
fn load_keychain_key() -> Result<[u8; 32]> {
    Err(anyhow!("login keychain backend is only available on macOS"))
}

fn backend_key(factory_home: &Path, backend: AuthBackend) -> Result<[u8; 32]> {
    match backend {
        AuthBackend::File => load_key_file(&factory_home.join("auth.v2.key")),
        AuthBackend::LoginKeychain => load_keychain_key(),
    }
}

/// Build the session state from decrypted plaintext. The plaintext must
/// already be validated by [`parse_plaintext`].
fn auth_from_plaintext(
    plaintext: Value,
    backend: AuthBackend,
    blob_path: PathBuf,
    key: [u8; 32],
    source_bytes: Vec<u8>,
) -> AuthV2 {
    let access_token = plaintext
        .get("access_token")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let refresh_token = plaintext
        .get("refresh_token")
        .and_then(Value::as_str)
        .map(str::to_string);
    let (expires_at, user_id, org_jwt, _) = jwt_claims(&access_token);
    // The plaintext records which org Droid is actively operating in; the JWT
    // claim only reflects the org the token was minted for and goes stale when
    // the user switches organizations without re-authenticating.
    let organization_id = plaintext
        .get("active_organization_id")
        .and_then(Value::as_str)
        .map(str::to_string)
        .filter(|org| !org.is_empty())
        .or(org_jwt);
    AuthV2 {
        access_token,
        refresh_token,
        user_id,
        organization_id,
        expires_at,
        backend,
        blob_path,
        key,
        plaintext,
        source_bytes,
    }
}

fn decrypt_blob(path: &Path, key: &[u8; 32], backend: AuthBackend) -> Result<AuthV2> {
    let content =
        std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    let (iv, tag, ct) = parse_blob(&content)?;
    let plaintext_bytes = decrypt(key, &iv, &tag, &ct)?;
    let plaintext = parse_plaintext(&plaintext_bytes)?;
    Ok(auth_from_plaintext(
        plaintext,
        backend,
        path.to_path_buf(),
        *key,
        content.into_bytes(),
    ))
}

/// Path of the recovery copy next to a blob: when a write-back cannot be
/// installed at the real blob path, the rotated credentials are preserved
/// there rather than dropped (see [`write_back`]).
fn recovery_path(blob_path: &Path) -> PathBuf {
    let mut os = blob_path.as_os_str().to_os_string();
    os.push(".tokscale-recovery");
    PathBuf::from(os)
}

/// Pick the freshest session out of every decryptable candidate. Stale
/// leftover copies (from older installs, other backends or outdated recovery
/// files) lose to whichever copy Droid actually keeps up to date: strictly
/// fresher expiries win, a dated session beats an undated one, and ties keep
/// the earlier candidate — candidates are ordered canonical-before-recovery
/// so a recovery copy only wins when it is genuinely fresher.
fn pick_freshest(candidates: Vec<AuthV2>) -> Option<AuthV2> {
    let mut best: Option<AuthV2> = None;
    for auth in candidates {
        let replace = match (&best, auth.expires_at) {
            (None, _) => true,
            (Some(current), Some(exp)) => current.expires_at.map(|cur| exp > cur).unwrap_or(true),
            (Some(_), None) => false,
        };
        if replace {
            best = Some(auth);
        }
    }
    best
}

/// Load the freshest decryptable auth.v2 session. A recovery copy may supply
/// newer tokens only for the verified user and organization of its canonical
/// blob; it cannot establish a login on its own.
pub fn load_auth_v2(factory_home: &Path) -> Option<AuthV2> {
    load_auth_v2_with_key_resolver(factory_home, |backend| backend_key(factory_home, backend))
}

fn load_auth_v2_with_key_resolver(
    factory_home: &Path,
    key_for: impl Fn(AuthBackend) -> Result<[u8; 32]>,
) -> Option<AuthV2> {
    let mut candidates = Vec::new();
    for backend in [AuthBackend::LoginKeychain, AuthBackend::File] {
        let canonical = factory_home.join(backend.blob_name());
        if !canonical.exists() {
            continue;
        }
        let Ok(key) = key_for(backend) else {
            continue;
        };
        let Ok(auth) = decrypt_blob(&canonical, &key, backend) else {
            continue;
        };
        let recovered = auth.concordant_scope().and_then(|scope| {
            let mut recovered = decrypt_blob(&recovery_path(&canonical), &key, backend).ok()?;
            if recovered.concordant_scope() != Some(scope) {
                return None;
            }
            // Compare the exact bytes that established scope before replacing
            // the canonical file. Never install into a missing destination.
            recovered.blob_path = canonical;
            recovered.organization_id = scope.1.map(str::to_owned);
            recovered.source_bytes = auth.source_bytes.clone();
            Some(recovered)
        });
        candidates.push(auth);
        candidates.extend(recovered);
    }
    pick_freshest(candidates)
}

/// Determine the current scope using canonical blobs only. A recovery copy
/// may hold a rotated token, but does not establish a current login. Reject
/// an unreadable candidate or ambiguity rather than trusting another backend.
pub(crate) fn load_current_auth_v2(factory_home: &Path) -> Option<AuthV2> {
    load_current_auth_v2_with_key_resolver(factory_home, |backend| {
        backend_key(factory_home, backend)
    })
}

fn load_current_auth_v2_with_key_resolver(
    factory_home: &Path,
    key_for: impl Fn(AuthBackend) -> Result<[u8; 32]>,
) -> Option<AuthV2> {
    let mut candidates: Vec<AuthV2> = Vec::new();
    for backend in [AuthBackend::LoginKeychain, AuthBackend::File] {
        let canonical = factory_home.join(backend.blob_name());
        if !canonical.try_exists().ok()? {
            continue;
        }
        let key = key_for(backend).ok()?;
        let mut auth = decrypt_blob(&canonical, &key, backend).ok()?;
        auth.organization_id = auth.checked_active_scope()?.1.map(str::to_owned);
        if candidates
            .first()
            .is_some_and(|other| !auth.has_same_scope(other))
        {
            return None;
        }
        candidates.push(auth);
    }
    pick_freshest(candidates)
}

/// Parse the WorkOS authenticate response into `(access_token, refresh_token)`.
fn parse_refresh_response(body: &Value) -> Result<(String, String)> {
    let access = body
        .get("access_token")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("WorkOS refresh response missing access_token"))?;
    let refresh = body
        .get("refresh_token")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("WorkOS refresh response missing refresh_token"))?;
    Ok((access.to_string(), refresh.to_string()))
}

/// Install `contents` at `path` by writing `tmp_path` and renaming it over
/// the target, so concurrent readers never observe a half-written blob. The
/// temporary file is created owner-only from the start: a plain `write`
/// followed by `set_permissions` leaves a window where the rotated
/// credentials are readable under the process umask.
fn write_blob_atomic(path: &Path, tmp_path: &Path, contents: &str) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(tmp_path)
            .and_then(|mut file| std::io::Write::write_all(&mut file, contents.as_bytes()))
            .context("writing temporary blob")?;
    }
    #[cfg(not(unix))]
    std::fs::write(tmp_path, contents).context("writing temporary blob")?;
    std::fs::rename(tmp_path, path).context("replacing auth.v2 blob")?;
    Ok(())
}

/// Best-effort preservation of a rotated blob that could not be installed at
/// the real path: once WorkOS consumes the old refresh token server-side the
/// rotated pair exists only in memory, so losing it here would cost both
/// tokscale and Droid the session. All errors are ignored — the failure that
/// triggered the recovery write is the one that matters.
fn write_recovery_blob(blob_path: &Path, encoded: &str) {
    let recovery = recovery_path(blob_path);
    let mut tmp_os = recovery.as_os_str().to_os_string();
    tmp_os.push(".tmp");
    let _ = write_blob_atomic(&recovery, Path::new(&tmp_os), encoded);
}

/// Re-encrypt the plaintext with rotated tokens and atomically replace the
/// canonical blob it belongs to — even when the plaintext came from a recovery
/// copy. Every other field is preserved byte-for-byte. After the rename the
/// file is decrypted again as a round-trip check; the original bytes are
/// restored if verification fails, so Droid's login can never be corrupted
/// silently by a write regression.
///
/// Returns `Ok(true)` when the rotated pair was installed, and `Ok(false)`
/// when the write was skipped because the blob changed since it was loaded —
/// a concurrent Droid rotation must win, and the refreshed tokens remain
/// usable in memory either way. Whenever the encrypted blob was produced but
/// could not be installed, a copy is preserved next to the blob as
/// `<blob>.tokscale-recovery`.
fn write_back(auth: &AuthV2, new_access: &str, new_refresh: &str) -> Result<bool> {
    let mut updated = auth.plaintext.clone();
    updated["access_token"] = Value::String(new_access.to_string());
    updated["refresh_token"] = Value::String(new_refresh.to_string());
    let serialized = serde_json::to_vec(&updated).context("serializing updated auth.v2")?;
    let encoded = encrypt(&auth.key, &serialized)?;

    let recovery = recovery_path(&auth.blob_path);
    let recovery_snapshot = auth.concordant_scope().and_then(|scope| {
        if !recovery.is_file() {
            return None;
        }
        let copy = decrypt_blob(&recovery, &auth.key, auth.backend).ok()?;
        (copy.concordant_scope() == Some(scope)).then_some((scope, copy.source_bytes))
    });

    // Compare before writing: Droid may have rotated the blob or signed out
    // since it was loaded. Do not overwrite a different session or recreate
    // a missing one.
    let current_bytes = match std::fs::read(&auth.blob_path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(err) => {
            write_recovery_blob(&auth.blob_path, &encoded);
            return Err(err).context("re-reading blob before write");
        }
    };
    if current_bytes != auth.source_bytes {
        return Ok(false);
    }

    let tmp_path = auth.blob_path.with_extension("tokscale-tmp");
    if let Err(err) = write_blob_atomic(&auth.blob_path, &tmp_path, &encoded) {
        write_recovery_blob(&auth.blob_path, &encoded);
        return Err(err);
    }

    let verified = decrypt_blob(&auth.blob_path, &auth.key, auth.backend)
        .ok()
        .filter(|check| check.access_token == new_access);
    let Some(verified) = verified else {
        write_recovery_blob(&auth.blob_path, &encoded);
        let restore_result = std::fs::write(&auth.blob_path, &current_bytes);
        return match restore_result {
            Ok(()) => Err(anyhow!(
                "auth.v2 write-back verification failed; original blob restored"
            )),
            Err(restore_err) => Err(anyhow!(
                "auth.v2 write-back verification failed and restoring the original blob failed as well ({restore_err}); the blob on disk is the unverified write"
            )),
        };
    };

    // The installed refresh supersedes only the verified, unchanged recovery
    // copy for this session. Leave unreadable or other-scope copies untouched.
    if let Some((scope, bytes)) = recovery_snapshot {
        if verified.concordant_scope() == Some(scope)
            && std::fs::read(&recovery).is_ok_and(|current| current == bytes)
        {
            let _ = std::fs::remove_file(recovery);
        }
    }
    Ok(true)
}

/// WorkOS `refresh_token` grant body. `organization_id` scopes the refreshed
/// session to the organization Droid is actively operating in — the org
/// resolved when the blob was loaded, which the cache identity also keys on.
fn refresh_request_body(
    client_id: &str,
    refresh_token: &str,
    organization_id: Option<&str>,
) -> Value {
    let mut body = serde_json::json!({
        "grant_type": "refresh_token",
        "client_id": client_id,
        "refresh_token": refresh_token,
    });
    if let Some(org) = organization_id.filter(|org| !org.is_empty()) {
        body["organization_id"] = Value::String(org.to_string());
    }
    body
}

/// Exchange the refresh token at WorkOS. Callers must persist the rotated
/// pair because the presented token is retired after a 30 second grace window.
async fn request_token_refresh(auth: &AuthV2) -> Result<(String, String)> {
    let refresh_token = auth
        .refresh_token
        .clone()
        .ok_or_else(|| anyhow!("auth.v2 plaintext has no refresh_token"))?;
    let (_, _, _, client_id) = jwt_claims(&auth.access_token);
    let client_id = client_id.ok_or_else(|| anyhow!("access token has no client_id claim"))?;

    let client = tokscale_core::http::client_builder()
        .timeout(HTTP_TIMEOUT)
        .build()
        .context("building HTTP client")?;
    let response = client
        .post(WORKOS_AUTHENTICATE_URL)
        .json(&refresh_request_body(
            &client_id,
            &refresh_token,
            auth.organization_id.as_deref(),
        ))
        .send()
        .await
        .context("WorkOS refresh request failed")?;
    let status = response.status();
    let body: Value = response
        .json()
        .await
        .context("WorkOS refresh response was not JSON")?;
    if !status.is_success() {
        let error = body
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        return Err(anyhow!("WorkOS refresh rejected: {error}"));
    }
    parse_refresh_response(&body)
}

async fn refresh_and_persist(auth: &AuthV2) -> Result<AuthV2> {
    let (new_access, new_refresh) = request_token_refresh(auth).await?;
    if write_back(auth, &new_access, &new_refresh)? {
        // Re-read the freshly written blob so downstream state matches disk.
        let factory_home = auth
            .blob_path
            .parent()
            .ok_or_else(|| anyhow!("blob path has no parent"))?;
        return load_auth_v2(factory_home).ok_or_else(|| anyhow!("re-reading rotated credentials"));
    }

    // The write was skipped because Droid rewrote the blob while the refresh
    // was in flight; its newer session stays authoritative on disk. The
    // rotated pair WorkOS just minted is valid regardless, so hand it to the
    // caller in memory rather than failing the run.
    let mut plaintext = auth.plaintext.clone();
    plaintext["access_token"] = Value::String(new_access);
    plaintext["refresh_token"] = Value::String(new_refresh);
    Ok(auth_from_plaintext(
        plaintext,
        auth.backend,
        auth.blob_path.clone(),
        auth.key,
        auth.source_bytes.clone(),
    ))
}

/// Resolve a usable Factory user access token from auth.v2, refreshing it
/// through WorkOS when expired. Returns `None` when no decryptable backend
/// exists, and an error message string when credentials exist but could not be
/// made usable.
pub async fn resolve_user_token(factory_home: &Path) -> Result<Option<AuthV2>> {
    let Some(auth) = load_auth_v2(factory_home) else {
        return Ok(None);
    };
    if !auth.needs_refresh(now_secs()) {
        return Ok(Some(auth));
    }
    match refresh_and_persist(&auth).await {
        Ok(fresh) => Ok(Some(fresh)),
        Err(err) => {
            // A concurrent Droid refresh may have rotated the same token first
            // (WorkOS only tolerates replays within 30 seconds). Re-read the
            // blob: if whoever won the race persisted a valid session, use it.
            if let Some(reread) = load_auth_v2(factory_home) {
                if !reread.needs_refresh(now_secs()) {
                    return Ok(Some(reread));
                }
            }
            Err(err.context(
                "Factory session expired and refresh failed; run `droid` once to renew it",
            ))
        }
    }
}

/// Reconfirm the selected canonical scope before using its token. Do not
/// fall back to recovery data or a different account if Droid changes scope.
pub(crate) async fn resolve_loaded_user_token(auth: &AuthV2) -> Result<AuthV2> {
    let factory_home = auth
        .blob_path
        .parent()
        .ok_or_else(|| anyhow!("blob path has no parent"))?;
    let current_usable_session = || {
        load_current_auth_v2(factory_home).filter(|current| {
            current.has_same_scope(auth)
                && current.token_matches_active_organization()
                && !current.needs_refresh(now_secs())
        })
    };
    if !auth.needs_refresh(now_secs()) {
        if !auth.token_matches_active_organization() {
            return Err(anyhow!(
                "Factory access token does not match the active organization"
            ));
        }
        return current_usable_session()
            .context("Factory session could not be verified before sync");
    }
    let refresh = async {
        let (access, refresh) = request_token_refresh(auth).await?;
        write_back(auth, &access, &refresh)
    }
    .await;

    // Reconfirm the canonical scope after the request, including when Droid
    // wins the race and a different refresh already wrote the current token.
    if let Some(current) = current_usable_session() {
        return Ok(current);
    }
    match refresh {
        Err(err) => Err(
            err.context("Factory session expired and refresh failed; run `droid` once to renew it")
        ),
        Ok(_) => Err(anyhow!(
            "Factory session could not be verified after refresh"
        )),
    }
}

pub fn factory_home_dir() -> Option<PathBuf> {
    crate::paths::home_dir().map(|home| home.join(".factory"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_key() -> [u8; 32] {
        let mut key = [0u8; 32];
        for (i, byte) in key.iter_mut().enumerate() {
            *byte = i as u8;
        }
        key
    }

    /// Mirror of the Droid format: base64 segments joined by colons.
    fn make_blob(key: &[u8; 32], plaintext: &[u8], iv: [u8; 16]) -> String {
        let cipher = Aes256Gcm16::new(key.into());
        let combined = cipher
            .encrypt(Nonce::from_slice(&iv), plaintext)
            .expect("encrypt");
        let split = combined.len() - 16;
        let (ct, tag) = combined.split_at(split);
        format!("{}:{}:{}", B64.encode(iv), B64.encode(tag), B64.encode(ct))
    }

    fn fake_jwt(exp: i64, sub: &str, org: &str, client_id: &str) -> String {
        let header = B64URL.encode(r#"{"alg":"RS256"}"#);
        let payload = B64URL.encode(
            serde_json::to_vec(&serde_json::json!({
                "exp": exp,
                "sub": sub,
                "org_id": org,
                "client_id": client_id,
                "iss": "https://api.workos.com",
            }))
            .unwrap(),
        );
        format!("{header}.{payload}.sig")
    }

    fn plaintext_json(access: &str, refresh: &str) -> Vec<u8> {
        serde_json::to_vec(&serde_json::json!({
            "access_token": access,
            "refresh_token": refresh,
            "active_organization_id": "ext-org-123",
            "whoami": {"isEnterprise": false},
        }))
        .unwrap()
    }

    /// Generated with Node.js `crypto.createCipheriv("aes-256-gcm", key, iv)`
    /// using a 16-byte IV — the exact primitive Droid is built on. If this
    /// decrypts, the Rust implementation is wire-compatible with real blobs.
    #[test]
    fn decrypts_node_js_produced_blob() {
        let key = test_key();
        let blob = "ZGVmZ2hpamtsbW5vcHFycw==:eybMvP3j/9M58dAJa4EBWg==:o5EiModxVKvtjcLiIrnOX3gYNrT5nY976ON8C/qcJeRZs+uqEq6QqV57IG5yH+4I+y8w1Y3DJYBUfah67yDxSxR3zvQYkLUt4jcQqhNbixMOcg7eUTB/iRAzz4SXHkAC4Db1V7+5AyfXB4+o2N2C33htaiY=";
        let (iv, tag, ct) = parse_blob(blob).expect("parse");
        let pt = decrypt(&key, &iv, &tag, &ct).expect("decrypt node blob");
        let parsed = parse_plaintext(&pt).expect("plaintext json");
        assert_eq!(
            parsed.get("access_token").and_then(Value::as_str),
            Some("interop-check")
        );
    }

    #[test]
    fn blob_round_trip_preserves_plaintext() {
        let key = test_key();
        let pt = plaintext_json("token-a", "refresh-a");
        let blob = make_blob(&key, &pt, [7u8; 16]);
        let (iv, tag, ct) = parse_blob(&blob).expect("parse");
        let out = decrypt(&key, &iv, &tag, &ct).expect("decrypt");
        assert_eq!(out, pt);
    }

    #[test]
    fn parse_blob_rejects_missing_segments() {
        assert!(parse_blob("").is_err());
        assert!(parse_blob("AAAA").is_err());
        assert!(parse_blob(&format!(
            "{}:{}",
            B64.encode([0u8; 16]),
            B64.encode([0u8; 16])
        ))
        .is_err());
    }

    #[test]
    fn parse_blob_rejects_wrong_iv_len() {
        let bad = format!(
            "{}:{}:{}",
            B64.encode([0u8; 12]),
            B64.encode([0u8; 16]),
            B64.encode(b"x")
        );
        assert!(parse_blob(&bad).is_err());
    }

    #[test]
    fn decrypt_rejects_wrong_key() {
        let key = test_key();
        let pt = plaintext_json("token-a", "refresh-a");
        let blob = make_blob(&key, &pt, [7u8; 16]);
        let (iv, tag, ct) = parse_blob(&blob).unwrap();
        let mut wrong = test_key();
        wrong[0] ^= 0xff;
        assert!(decrypt(&wrong, &iv, &tag, &ct).is_err());
    }

    #[test]
    fn decrypt_rejects_tampered_ciphertext() {
        let key = test_key();
        let pt = plaintext_json("token-a", "refresh-a");
        let blob = make_blob(&key, &pt, [7u8; 16]);
        let (iv, tag, mut ct) = parse_blob(&blob).unwrap();
        ct[0] ^= 1;
        assert!(decrypt(&key, &iv, &tag, &ct).is_err());
    }

    #[test]
    fn encrypt_output_parses_as_droid_format() {
        let key = test_key();
        let pt = plaintext_json("token-a", "refresh-a");
        let blob = encrypt(&key, &pt).expect("encrypt");
        let (iv, tag, ct) = parse_blob(&blob).expect("parse own output");
        assert_eq!(decrypt(&key, &iv, &tag, &ct).unwrap(), pt);
    }

    #[test]
    fn encrypt_uses_random_iv() {
        let key = test_key();
        let pt = plaintext_json("token-a", "refresh-a");
        let a = encrypt(&key, &pt).unwrap();
        let b = encrypt(&key, &pt).unwrap();
        assert_ne!(a, b, "two encryptions of the same plaintext must differ");
    }

    #[test]
    fn jwt_claims_extracts_exp_sub_org_client() {
        let token = fake_jwt(1_800_000_000, "user_abc", "org_xyz", "client_123");
        let (exp, sub, org, client) = jwt_claims(&token);
        assert_eq!(exp, Some(1_800_000_000));
        assert_eq!(sub.as_deref(), Some("user_abc"));
        assert_eq!(org.as_deref(), Some("org_xyz"));
        assert_eq!(client.as_deref(), Some("client_123"));
    }

    #[test]
    fn jwt_claims_handles_garbage() {
        assert_eq!(jwt_claims("not-a-jwt"), (None, None, None, None));
        assert_eq!(jwt_claims(""), (None, None, None, None));
    }

    #[test]
    fn parse_plaintext_requires_access_token() {
        assert!(parse_plaintext(br#"{"refresh_token":"x"}"#).is_err());
        assert!(parse_plaintext(b"not json").is_err());
        assert!(parse_plaintext(br#"{"access_token":"x"}"#).is_ok());
    }

    #[test]
    fn needs_refresh_respects_margin() {
        let key = test_key();
        let exp = 1_000_000_000i64;
        let auth = AuthV2 {
            access_token: String::new(),
            refresh_token: None,
            user_id: None,
            organization_id: None,
            expires_at: Some(exp),
            backend: AuthBackend::File,
            blob_path: PathBuf::new(),
            key,
            plaintext: Value::Null,
            source_bytes: Vec::new(),
        };
        assert!(!auth.needs_refresh(exp - EXPIRY_MARGIN_SECS - 1));
        assert!(auth.needs_refresh(exp - EXPIRY_MARGIN_SECS));
        assert!(auth.needs_refresh(exp));
    }

    #[test]
    fn parse_refresh_response_extracts_both_tokens() {
        let body = serde_json::json!({
            "access_token": "at",
            "refresh_token": "rt",
            "user": {"id": "u"},
        });
        let (at, rt) = parse_refresh_response(&body).unwrap();
        assert_eq!(at, "at");
        assert_eq!(rt, "rt");
        assert!(parse_refresh_response(&serde_json::json!({"access_token": "at"})).is_err());
    }

    fn write_backend(
        dir: &Path,
        backend: AuthBackend,
        key: &[u8; 32],
        access: &str,
        refresh: &str,
    ) {
        std::fs::create_dir_all(dir).unwrap();
        let pt = plaintext_json(access, refresh);
        let blob = make_blob(key, &pt, [3u8; 16]);
        std::fs::write(dir.join(backend.blob_name()), blob).unwrap();
    }

    #[test]
    fn load_auth_v2_reads_file_backend() {
        let dir = std::env::temp_dir().join(format!("tokscale-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let key = test_key();
        let token = fake_jwt(2_000_000_000, "user_abc", "org_xyz", "client_123");
        write_backend(&dir, AuthBackend::File, &key, &token, "rt");
        std::fs::write(dir.join("auth.v2.key"), B64.encode(key)).unwrap();

        let auth = load_auth_v2(&dir).expect("loads");
        assert_eq!(auth.backend, AuthBackend::File);
        assert_eq!(auth.access_token, token);
        assert_eq!(auth.refresh_token.as_deref(), Some("rt"));
        assert_eq!(auth.user_id.as_deref(), Some("user_abc"));
        // active_organization_id wins over the JWT org_id claim.
        assert_eq!(auth.organization_id.as_deref(), Some("ext-org-123"));
        assert_eq!(auth.expires_at, Some(2_000_000_000));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_auth_v2_prefers_fresher_expiry() {
        let dir = tempfile::tempdir().unwrap();
        let file_key = test_key();
        let keychain_key = [0xa5; 32];
        let stale = fake_jwt(1_000_000_000, "user_abc", "org", "client");
        let fresh = fake_jwt(2_000_000_000, "user_abc", "org", "client");
        write_backend(dir.path(), AuthBackend::File, &file_key, &stale, "rt-old");
        write_backend(
            dir.path(),
            AuthBackend::LoginKeychain,
            &keychain_key,
            &fresh,
            "rt-new",
        );

        let auth = load_auth_v2_with_key_resolver(dir.path(), |backend| {
            Ok(match backend {
                AuthBackend::LoginKeychain => keychain_key,
                AuthBackend::File => file_key,
            })
        })
        .expect("loads");
        assert_eq!(auth.backend, AuthBackend::LoginKeychain);
        assert_eq!(auth.access_token, fresh);
        assert_eq!(auth.expires_at, Some(2_000_000_000));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn keychain_lookup_reads_complete_successful_output() {
        let key = test_key();
        let auth = run_keychain_lookup(
            std::process::Command::new("/bin/sh").args([
                "-c",
                r#"printf '%s\n' "$1""#,
                "fixture",
                &B64.encode(key),
            ]),
            KEYCHAIN_LOOKUP_TIMEOUT,
        )
        .expect("reads the synthetic key");
        assert_eq!(auth, key);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn keychain_lookup_kills_and_reaps_stalled_child() {
        let dir = tempfile::tempdir().unwrap();
        let pid_path = dir.path().join("pid");
        let started = std::time::Instant::now();
        let error = run_keychain_lookup(
            std::process::Command::new("/bin/sh")
                .args([
                    "-c",
                    r#"printf '%s\n' "$$" > "$1"; printf '%s\n' "$2"; exec /bin/sleep 10"#,
                    "fixture",
                ])
                .arg(&pid_path)
                .arg(B64.encode(test_key())),
            KEYCHAIN_LOOKUP_TIMEOUT,
        )
        .expect_err("a timely-looking key is not enough without successful exit");
        assert!(error.to_string().contains("timed out"), "{error:#}");
        assert!(started.elapsed() < Duration::from_secs(5));

        let pid: libc::pid_t = std::fs::read_to_string(pid_path)
            .expect("fake helper started")
            .trim()
            .parse()
            .unwrap();
        let mut status = 0;
        let waited = unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) };
        let error = std::io::Error::last_os_error();
        assert_eq!(waited, -1);
        assert_eq!(error.raw_os_error(), Some(libc::ECHILD));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn keychain_lookup_rejects_oversized_output() {
        let error = run_keychain_lookup(
            std::process::Command::new("/bin/sh").args([
                "-c",
                r#"printf '%s\n' "$1""#,
                "fixture",
                &format!(
                    "{:<width$}",
                    B64.encode(test_key()),
                    width = KEYCHAIN_STDOUT_LIMIT as usize
                ),
            ]),
            KEYCHAIN_LOOKUP_TIMEOUT,
        )
        .expect_err("oversized output is not accepted even when it trims to a key");
        assert!(error.to_string().contains("output exceeded"), "{error:#}");
    }

    #[test]
    fn load_current_auth_v2_requires_verifiable_agreeing_canonical_scope() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let key = test_key();
        let token = fake_jwt(2_000_000_000, "current-user", "ext-org-123", "client");
        let other_user = fake_jwt(2_100_000_000, "other-user", "ext-org-123", "client");
        let keychain_blob = home.join(AuthBackend::LoginKeychain.blob_name());
        let key_for = |_| Ok(key);
        write_backend(home, AuthBackend::LoginKeychain, &key, &token, "rt");
        std::fs::rename(&keychain_blob, recovery_path(&keychain_blob)).unwrap();
        assert!(load_current_auth_v2_with_key_resolver(home, |_| {
            panic!("a recovery-only blob must not invoke key lookup")
        })
        .is_none());

        write_backend(home, AuthBackend::File, &key, &token, "rt");
        let auth = load_current_auth_v2_with_key_resolver(home, key_for).unwrap();
        assert_eq!(auth.backend, AuthBackend::File);
        assert!(auth.token_matches_active_organization());

        write_backend(home, AuthBackend::LoginKeychain, &key, &other_user, "rt");
        assert!(load_current_auth_v2_with_key_resolver(home, key_for).is_none());
        assert!(load_current_auth_v2_with_key_resolver(home, |backend| {
            if backend == AuthBackend::LoginKeychain {
                return Err(anyhow!("synthetic keychain failure"));
            }
            Ok(key)
        })
        .is_none());

        let new_token = fake_jwt(2_100_000_000, "current-user", "ext-org-123", "client");
        write_backend(home, AuthBackend::LoginKeychain, &key, &new_token, "rt");
        let auth = load_current_auth_v2_with_key_resolver(home, key_for).unwrap();
        assert_eq!(auth.access_token, new_token);
        assert!(auth.token_matches_active_organization());
    }

    #[test]
    fn load_current_auth_v2_does_not_replace_explicit_cleared_org_with_token_org() {
        let dir = tempfile::tempdir().unwrap();
        let key = test_key();
        let canonical = dir.path().join(AuthBackend::File.blob_name());
        let org_token = fake_jwt(2_000_000_000, "current-user", "previous-org", "client");
        let personal_token = format!("header.{}.sig", B64URL.encode(br#"{"sub":"current-user"}"#));
        for (token, active_org, expected) in [
            (&org_token, None, Some(Some("previous-org"))),
            (&org_token, Some(Value::Null), None),
            (&org_token, Some(Value::String(String::new())), None),
            (&org_token, Some(Value::String(" ".to_string())), None),
            (&org_token, Some(Value::Bool(false)), None),
            (&personal_token, Some(Value::Null), Some(None)),
            (
                &personal_token,
                Some(Value::String(" ".to_string())),
                Some(None),
            ),
            (&personal_token, Some(Value::Bool(false)), None),
        ] {
            let mut plaintext = serde_json::json!({"access_token": token});
            if let Some(active_org) = active_org {
                plaintext["active_organization_id"] = active_org;
            }
            let blob = make_blob(&key, &serde_json::to_vec(&plaintext).unwrap(), [3; 16]);
            std::fs::write(&canonical, blob).unwrap();

            let current = load_current_auth_v2_with_key_resolver(dir.path(), |_| Ok(key));
            assert_eq!(
                current.as_ref().map(|auth| auth.organization_id.as_deref()),
                expected
            );
            assert!(load_auth_v2_with_key_resolver(dir.path(), |_| Ok(key)).is_some());
        }
    }

    #[tokio::test]
    async fn resolve_loaded_user_token_rechecks_fresh_session_against_canonical() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let key = test_key();
        std::fs::write(home.join("auth.v2.key"), B64.encode(key)).unwrap();
        let canonical = home.join(AuthBackend::File.blob_name());
        let write_scope = |user, org, token_org, expiry| {
            let token = fake_jwt(expiry, user, token_org, "client");
            let plaintext = serde_json::json!({
                "access_token": &token,
                "active_organization_id": org,
            });
            let blob = make_blob(&key, &serde_json::to_vec(&plaintext).unwrap(), [3; 16]);
            std::fs::write(&canonical, blob).unwrap();
            token
        };
        write_scope("user", "current-org", "current-org", i64::MAX - 1);
        let captured = load_current_auth_v2(home).expect("verified synthetic startup session");
        assert!(!captured.needs_refresh(now_secs()));

        let current = write_scope("user", "current-org", "current-org", i64::MAX);
        let reread = resolve_loaded_user_token(&captured)
            .await
            .expect("same verified scope");
        assert_eq!(reread.access_token, current);

        for (user, org, token_org, expiry) in [
            ("other-user", "current-org", "current-org", i64::MAX),
            ("user", "other-org", "other-org", i64::MAX),
            ("user", "current-org", "other-org", i64::MAX),
            ("user", "current-org", "current-org", 1),
        ] {
            write_scope(user, org, token_org, expiry);
            assert!(resolve_loaded_user_token(&captured).await.is_err());
        }
        std::fs::write(&canonical, "invalid-canonical").unwrap();
        assert!(resolve_loaded_user_token(&captured).await.is_err());
        std::fs::remove_file(&canonical).unwrap();
        assert!(resolve_loaded_user_token(&captured).await.is_err());
    }

    #[test]
    fn token_with_previous_organization_disagrees_with_active_organization() {
        let dir = tempfile::tempdir().unwrap();
        let token = fake_jwt(2_000_000_000, "current-user", "previous-org", "client");
        write_backend(dir.path(), AuthBackend::File, &test_key(), &token, "rt");
        let auth = load_current_auth_v2_with_key_resolver(dir.path(), |_| Ok(test_key())).unwrap();
        assert!(!auth.token_matches_active_organization());
    }

    #[test]
    fn write_back_rotates_tokens_and_preserves_fields() {
        let dir = std::env::temp_dir().join(format!("tokscale-test-wb-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let key = test_key();
        let old = fake_jwt(1_000_000_000, "user_abc", "org", "client");
        write_backend(&dir, AuthBackend::File, &key, &old, "rt-old");
        std::fs::write(dir.join("auth.v2.key"), B64.encode(key)).unwrap();
        let auth = load_auth_v2(&dir).expect("loads");

        let new = fake_jwt(2_000_000_000, "user_abc", "org", "client");
        write_back(&auth, &new, "rt-new").expect("write back");

        let reread = load_auth_v2(&dir).expect("re-reads");
        assert_eq!(reread.access_token, new);
        assert_eq!(reread.refresh_token.as_deref(), Some("rt-new"));
        // Unrelated fields survive the rotation untouched.
        assert_eq!(
            reread
                .plaintext
                .get("active_organization_id")
                .and_then(Value::as_str),
            Some("ext-org-123")
        );
        assert_eq!(
            reread
                .plaintext
                .get("whoami")
                .and_then(|w| w.get("isEnterprise"))
                .and_then(Value::as_bool),
            Some(false)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn write_back_keeps_file_permissions_owner_only() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let dir =
                std::env::temp_dir().join(format!("tokscale-test-perm-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            let key = test_key();
            let old = fake_jwt(1_000_000_000, "user_abc", "org", "client");
            write_backend(&dir, AuthBackend::File, &key, &old, "rt-old");
            std::fs::write(dir.join("auth.v2.key"), B64.encode(key)).unwrap();
            let auth = load_auth_v2(&dir).expect("loads");
            write_back(&auth, &old, "rt-new").unwrap();
            let mode = std::fs::metadata(auth.blob_path)
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600, "blob must stay owner-only");
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn debug_redacts_secret_material() {
        let auth = AuthV2 {
            access_token: "secret-access-token".to_string(),
            refresh_token: Some("secret-refresh-token".to_string()),
            user_id: Some("user_abc".to_string()),
            organization_id: Some("org_xyz".to_string()),
            expires_at: Some(1_000_000_000),
            backend: AuthBackend::File,
            blob_path: PathBuf::from("/tmp/auth.v2.file"),
            key: test_key(),
            plaintext: serde_json::json!({"access_token": "secret-access-token"}),
            source_bytes: b"secret-blob-bytes".to_vec(),
        };
        let rendered = format!("{:?}", auth);
        for secret in [
            "secret-access-token",
            "secret-refresh-token",
            "secret-blob-bytes",
        ] {
            assert!(!rendered.contains(secret), "debug output leaks {secret}");
        }
        // Non-secret metadata stays visible for troubleshooting.
        assert!(rendered.contains("user_abc"));
        assert!(rendered.contains("org_xyz"));
    }

    fn candidate(backend: AuthBackend, exp: i64, access: &str) -> AuthV2 {
        AuthV2 {
            access_token: access.to_string(),
            refresh_token: None,
            user_id: None,
            organization_id: None,
            expires_at: Some(exp),
            backend,
            blob_path: PathBuf::new(),
            key: [0u8; 32],
            plaintext: Value::Null,
            source_bytes: Vec::new(),
        }
    }

    // Candidates arrive in load order: keychain backend first, file second,
    // canonical copy before its recovery copy.
    #[test]
    fn pick_freshest_prefers_fresher_keychain_over_stale_file() {
        let stale = candidate(AuthBackend::File, 1_000_000_000, "file-stale");
        let fresh = candidate(AuthBackend::LoginKeychain, 2_000_000_000, "keychain-fresh");
        let best = pick_freshest(vec![fresh, stale]).expect("a winner");
        assert_eq!(best.access_token, "keychain-fresh");
    }

    #[test]
    fn pick_freshest_stale_keychain_does_not_beat_fresher_file() {
        let fresh = candidate(AuthBackend::File, 2_000_000_000, "file-fresh");
        let stale = candidate(AuthBackend::LoginKeychain, 1_000_000_000, "keychain-stale");
        let best = pick_freshest(vec![stale, fresh]).expect("a winner");
        assert_eq!(best.access_token, "file-fresh");
    }

    #[test]
    fn pick_freshest_recovery_only_wins_when_strictly_fresher() {
        let canonical = candidate(AuthBackend::File, 1_000_000_000, "canonical");
        let tied = candidate(AuthBackend::File, 1_000_000_000, "recovery-tied");
        let best = pick_freshest(vec![canonical, tied]).expect("a winner");
        assert_eq!(
            best.access_token, "canonical",
            "ties keep the canonical copy"
        );

        let canonical = candidate(AuthBackend::File, 1_000_000_000, "canonical");
        let fresher = candidate(AuthBackend::File, 2_000_000_000, "recovery-fresher");
        let best = pick_freshest(vec![canonical, fresher]).expect("a winner");
        assert_eq!(best.access_token, "recovery-fresher");
    }

    #[test]
    fn write_back_skips_when_blob_changed_since_load() {
        let dir = std::env::temp_dir().join(format!("tokscale-test-race-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let key = test_key();
        let old = fake_jwt(1_000_000_000, "user_abc", "org", "client");
        write_backend(&dir, AuthBackend::File, &key, &old, "rt-old");
        std::fs::write(dir.join("auth.v2.key"), B64.encode(key)).unwrap();
        let auth = load_auth_v2(&dir).expect("loads");

        // Droid rotates the blob concurrently: the bytes on disk no longer
        // match the ones this session was loaded from.
        let droid = fake_jwt(1_500_000_000, "user_abc", "org", "client");
        write_backend(&dir, AuthBackend::File, &key, &droid, "rt-droid");

        let ours = fake_jwt(2_000_000_000, "user_abc", "org", "client");
        let written = write_back(&auth, &ours, "rt-ours").expect("write back");
        assert!(
            !written,
            "write-back must skip when the blob changed since load"
        );

        // Droid's rotation survives untouched.
        let reread = load_auth_v2(&dir).expect("re-reads");
        assert_eq!(reread.access_token, droid);
        assert_eq!(reread.refresh_token.as_deref(), Some("rt-droid"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn write_back_failure_preserves_rotated_pair_as_recovery() {
        let dir = std::env::temp_dir().join(format!("tokscale-test-rec-w-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let key = test_key();
        let old = fake_jwt(1_000_000_000, "user_abc", "org", "client");
        write_backend(&dir, AuthBackend::File, &key, &old, "rt-old");
        std::fs::write(dir.join("auth.v2.key"), B64.encode(key)).unwrap();
        let auth = load_auth_v2(&dir).expect("loads");

        // Break the blob path so the write-back cannot be installed: reading
        // a directory fails, which stands in for the disk failing mid-write.
        std::fs::remove_file(dir.join("auth.v2.file")).unwrap();
        std::fs::create_dir(dir.join("auth.v2.file")).unwrap();

        let new = fake_jwt(2_000_000_000, "user_abc", "org", "client");
        assert!(write_back(&auth, &new, "rt-new").is_err());

        let recovery = recovery_path(&auth.blob_path);
        let recovered = decrypt_blob(&recovery, &key, AuthBackend::File)
            .expect("rotated pair preserved as a decryptable recovery blob");
        assert_eq!(recovered.access_token, new);
        assert_eq!(recovered.refresh_token.as_deref(), Some("rt-new"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn write_back_from_same_scope_recovery_replaces_stale_canonical_and_cleans_up() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let key = test_key();
        let stale = fake_jwt(1_000_000_000, "user_abc", "ext-org-123", "client");
        let fresh = fake_jwt(2_000_000_000, "user_abc", "ext-org-123", "client");
        write_backend(home, AuthBackend::File, &key, &stale, "rt-stale");
        let canonical = home.join(AuthBackend::File.blob_name());
        let recovery = recovery_path(&canonical);
        let recovery_blob = make_blob(&key, &plaintext_json(&fresh, "rt-fresh"), [9; 16]);
        std::fs::write(&recovery, &recovery_blob).unwrap();
        let canonical_before = std::fs::read(&canonical).unwrap();

        let auth = load_auth_v2_with_key_resolver(home, |_| Ok(key)).expect("loads");
        assert_eq!(auth.access_token, fresh);
        assert_eq!(auth.blob_path, canonical);
        assert_eq!(auth.source_bytes, canonical_before);

        let rotated = fake_jwt(3_000_000_000, "user_abc", "ext-org-123", "client");
        assert!(write_back(&auth, &rotated, "rt-rotated").expect("write back"));
        let on_disk = load_auth_v2_with_key_resolver(home, |_| Ok(key)).expect("re-reads");
        assert_eq!(on_disk.access_token, rotated);
        assert_eq!(on_disk.refresh_token.as_deref(), Some("rt-rotated"));
        assert!(!recovery.exists());
        assert!(!recovery_path(&recovery).exists());

        // Sign-out after selection also wins; never use a captured recovery
        // token to create the canonical destination anew.
        std::fs::write(&canonical, canonical_before).unwrap();
        std::fs::write(&recovery, &recovery_blob).unwrap();
        let auth = load_auth_v2_with_key_resolver(home, |_| Ok(key)).expect("loads recovery");
        std::fs::remove_file(&canonical).unwrap();
        assert!(!write_back(&auth, &rotated, "rt-rotated").expect("skip logged-out write"));
        assert!(!canonical.exists());
        assert_eq!(std::fs::read_to_string(&recovery).unwrap(), recovery_blob);
    }

    #[test]
    fn load_auth_v2_ignores_recovery_when_canonical_is_missing_or_unreadable() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let key = test_key();
        let canonical = home.join(AuthBackend::File.blob_name());
        let recovery = recovery_path(&canonical);
        let token = fake_jwt(2_000_000_000, "user_abc", "ext-org-123", "client");
        let recovery_blob = make_blob(&key, &plaintext_json(&token, "rt-fresh"), [9; 16]);
        std::fs::write(&recovery, &recovery_blob).unwrap();

        assert!(load_auth_v2_with_key_resolver(home, |_| {
            panic!("a logged-out backend must not invoke key lookup")
        })
        .is_none());
        assert!(!canonical.exists());

        std::fs::write(&canonical, "invalid-canonical").unwrap();
        assert!(load_auth_v2_with_key_resolver(home, |_| Ok(key)).is_none());
        assert_eq!(std::fs::read_to_string(&recovery).unwrap(), recovery_blob);
    }

    #[test]
    fn load_auth_v2_ignores_recovery_for_a_different_user_or_org() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let key = test_key();
        let canonical = home.join(AuthBackend::File.blob_name());
        let recovery = recovery_path(&canonical);
        let token = fake_jwt(1_000_000_000, "user_abc", "ext-org-123", "client");
        write_backend(home, AuthBackend::File, &key, &token, "rt-canonical");

        for (user, jwt_org, active_org) in [
            ("other-user", "ext-org-123", "ext-org-123"),
            ("user_abc", "other-org", "other-org"),
            ("user_abc", "other-org", "ext-org-123"),
        ] {
            let newer = fake_jwt(2_000_000_000, user, jwt_org, "client");
            let plaintext = serde_json::json!({
                "access_token": newer,
                "refresh_token": "rt-recovery",
                "active_organization_id": active_org,
            });
            let blob = make_blob(&key, &serde_json::to_vec(&plaintext).unwrap(), [9; 16]);
            std::fs::write(&recovery, &blob).unwrap();
            let auth = load_auth_v2_with_key_resolver(home, |_| Ok(key)).expect("loads canonical");
            assert_eq!(auth.access_token, token);
            let rotated = fake_jwt(3_000_000_000, "user_abc", "ext-org-123", "client");
            assert!(write_back(&auth, &rotated, "rt-new").expect("write back"));
            assert_eq!(std::fs::read_to_string(&recovery).unwrap(), blob);
            write_backend(home, AuthBackend::File, &key, &token, "rt-canonical");
        }

        std::fs::write(&recovery, "unreadable-recovery").unwrap();
        let auth = load_auth_v2_with_key_resolver(home, |_| Ok(key)).expect("loads canonical");
        let rotated = fake_jwt(3_000_000_000, "user_abc", "ext-org-123", "client");
        assert!(write_back(&auth, &rotated, "rt-new").expect("write back"));
        assert_eq!(
            std::fs::read_to_string(&recovery).unwrap(),
            "unreadable-recovery"
        );
    }

    #[test]
    fn refresh_request_body_includes_organization_when_present() {
        let body = refresh_request_body("client_123", "rt", Some("ext-org-123"));
        assert_eq!(
            body.get("organization_id").and_then(Value::as_str),
            Some("ext-org-123")
        );
        assert_eq!(
            body.get("grant_type").and_then(Value::as_str),
            Some("refresh_token")
        );

        for missing in [None, Some("")] {
            let body = refresh_request_body("client_123", "rt", missing);
            assert!(body.get("organization_id").is_none());
        }
    }
}

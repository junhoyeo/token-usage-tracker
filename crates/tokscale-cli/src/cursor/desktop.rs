//! Cursor desktop credential decryption.
//!
//! Cursor stores `cursorAuth/accessToken` in `state.vscdb` as either the plain
//! JWT or an Electron `safeStorage` envelope
//! (`cursor-safe-storage:v1:<base64>`). The envelope is always `v10` followed by
//! a platform-specific body, and the key that unwraps it differs per platform:
//!
//! - macOS: AES-128-CBC with a key derived from the "Cursor Safe Storage"
//!   Keychain item (PBKDF2-HMAC-SHA1, 1003 rounds).
//! - Windows: AES-256-GCM with a 12-byte nonce, under an `os_crypt` key that
//!   Chromium keeps DPAPI-wrapped in the profile's `Local State`.
//!
//! Anything decrypted here is the user's own credential and must never be
//! logged; every error in this module names a mechanism, never a value.

use anyhow::Result;
#[cfg(any(target_os = "macos", target_os = "windows", test))]
use anyhow::{ensure, Context};
#[cfg(any(target_os = "macos", target_os = "windows", test))]
use base64::Engine;
use std::path::Path;

const PREFIX: &str = "cursor-safe-storage:v1:";
#[cfg(target_os = "macos")]
const MACOS_SALT: &[u8] = b"saltysalt";
#[cfg(target_os = "macos")]
const MACOS_ITERATIONS: u32 = 1003;
#[cfg(target_os = "macos")]
const MACOS_IV: [u8; 16] = [b' '; 16];
/// `v10` + 12-byte GCM nonce.
#[cfg(any(target_os = "windows", test))]
const WINDOWS_PREFIX_LEN: usize = 3 + 12;
#[cfg(any(target_os = "windows", test))]
const WINDOWS_TAG_LEN: usize = 16;
/// The DPAPI-wrapped key in `Local State` carries this marker before the blob.
#[cfg(target_os = "windows")]
const DPAPI_PREFIX: &[u8] = b"DPAPI";

pub(super) fn decode(token: String, state_db: &Path) -> Result<String> {
    let Some(encoded) = token.strip_prefix(PREFIX) else {
        return Ok(token);
    };

    #[cfg(target_os = "macos")]
    {
        let _ = state_db;
        let password = crate::commands::usage::helpers::read_keychain("Cursor Safe Storage")
            .context("Could not unlock Cursor desktop credentials")?;
        decrypt_macos(encoded, password.as_bytes())
    }

    #[cfg(target_os = "windows")]
    {
        let key = windows_safe_storage_key(state_db)
            .context("Could not load the Cursor Safe Storage key")?;
        decrypt_windows(encoded, &key)
    }

    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        let _ = (encoded, state_db);
        anyhow::bail!("Encrypted Cursor desktop credentials are not supported on this platform")
    }
}

/// Electron's macOS Safe Storage: PBKDF2-HMAC-SHA1 key, AES-128-CBC, PKCS#7.
#[cfg(target_os = "macos")]
fn decrypt_macos(encoded: &str, password: &[u8]) -> Result<String> {
    use aes::cipher::{block_padding::Pkcs7, BlockDecryptMut, KeyIvInit};
    use std::ffi::{c_char, c_int, c_uint};

    const PBKDF2: c_uint = 2;
    const HMAC_SHA1: c_uint = 1;

    unsafe extern "C" {
        fn CCKeyDerivationPBKDF(
            algorithm: c_uint,
            password: *const c_char,
            password_len: usize,
            salt: *const u8,
            salt_len: usize,
            prf: c_uint,
            rounds: c_uint,
            key: *mut u8,
            key_len: usize,
        ) -> c_int;
    }

    let mut data = decode_envelope(encoded)?;
    let mut key = [0; 16];
    // SAFETY: The password, salt and output pointers have the supplied lengths.
    let status = unsafe {
        CCKeyDerivationPBKDF(
            PBKDF2,
            password.as_ptr().cast(),
            password.len(),
            MACOS_SALT.as_ptr(),
            MACOS_SALT.len(),
            HMAC_SHA1,
            MACOS_ITERATIONS,
            key.as_mut_ptr(),
            key.len(),
        )
    };
    ensure!(status == 0, "Could not derive Cursor Safe Storage key");
    let plain = cbc::Decryptor::<aes::Aes128>::new(&key.into(), (&MACOS_IV).into())
        .decrypt_padded_mut::<Pkcs7>(&mut data[3..])
        .map_err(|_| anyhow::anyhow!("Could not decrypt Cursor desktop credentials"))?;
    Ok(std::str::from_utf8(plain)
        .context("Invalid Cursor desktop credential encoding")?
        .to_owned())
}

#[cfg(any(target_os = "macos", target_os = "windows", test))]
fn decode_envelope(encoded: &str) -> Result<Vec<u8>> {
    let data = base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .context("Invalid Cursor Safe Storage encoding")?;
    ensure!(
        data.starts_with(b"v10"),
        "Unsupported Cursor Safe Storage format"
    );
    Ok(data)
}

/// Electron's Windows Safe Storage: `v10` + 12-byte nonce + AES-256-GCM
/// ciphertext + 16-byte tag, under the profile's `os_crypt` key.
///
/// Compiled on every target so the envelope handling is unit-tested where the
/// key cannot be: only the DPAPI unwrap below is Windows-only.
#[cfg(any(target_os = "windows", test))]
fn decrypt_windows(encoded: &str, key: &[u8; 32]) -> Result<String> {
    use aes_gcm::aead::{Aead, KeyInit};
    use aes_gcm::{Aes256Gcm, Nonce};

    let data = decode_envelope(encoded)?;
    ensure!(
        data.len() > WINDOWS_PREFIX_LEN + WINDOWS_TAG_LEN,
        "Truncated Cursor Safe Storage payload"
    );
    let (nonce, sealed) = data[3..].split_at(12);
    let cipher = Aes256Gcm::new(key.into());
    let plain = cipher
        .decrypt(Nonce::from_slice(nonce), sealed)
        .map_err(|_| anyhow::anyhow!("Could not decrypt Cursor desktop credentials"))?;
    Ok(std::str::from_utf8(&plain)
        .context("Invalid Cursor desktop credential encoding")?
        .to_owned())
}

/// Unwrap the `os_crypt` key that Chromium keeps in the profile's `Local State`
/// under the current user's DPAPI master key.
#[cfg(target_os = "windows")]
fn windows_safe_storage_key(state_db: &Path) -> Result<[u8; 32]> {
    // `state.vscdb` lives at `<profile>/User/globalStorage/state.vscdb`.
    let profile = state_db
        .parent()
        .and_then(Path::parent)
        .and_then(Path::parent)
        .context("Could not locate the Cursor profile that holds its Local State")?;
    let local_state = profile.join("Local State");
    let text = std::fs::read_to_string(&local_state)
        .with_context(|| format!("Could not read {}", local_state.display()))?;
    let state: serde_json::Value =
        serde_json::from_str(&text).context("Invalid Cursor Local State JSON")?;
    let encoded = state
        .pointer("/os_crypt/encrypted_key")
        .and_then(serde_json::Value::as_str)
        .filter(|value| !value.is_empty())
        .context("Cursor Local State has no os_crypt.encrypted_key")?;
    let wrapped = base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .context("Invalid Cursor Local State key encoding")?;
    let blob = wrapped
        .strip_prefix(DPAPI_PREFIX)
        .context("Unexpected Cursor Local State key format")?;
    let key: [u8; 32] = dpapi_unprotect(blob)?
        .try_into()
        .map_err(|_| anyhow::anyhow!("Unexpected Cursor Safe Storage key length"))?;
    Ok(key)
}

/// Unprotect a current-user DPAPI blob with the native API, so the wrapped key
/// never leaves the process (a helper process would put it on a command line or
/// a pipe).
#[cfg(target_os = "windows")]
fn dpapi_unprotect(blob: &[u8]) -> Result<Vec<u8>> {
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Cryptography::{
        CryptUnprotectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB,
    };

    let input = CRYPT_INTEGER_BLOB {
        cbData: blob.len() as u32,
        pbData: blob.as_ptr() as *mut u8,
    };
    let mut output = CRYPT_INTEGER_BLOB::default();
    // SAFETY: `input` describes a live slice for the duration of the call and
    // the other pointers are null, which the API documents as "no entropy, no
    // reservation, no prompt". On success the OS allocates `output`, freed below.
    let status = unsafe {
        CryptUnprotectData(
            &input,
            std::ptr::null_mut(),
            std::ptr::null(),
            std::ptr::null(),
            std::ptr::null(),
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut output,
        )
    };
    if status == 0 {
        anyhow::bail!("Windows DPAPI could not unwrap the Cursor Safe Storage key");
    }
    // SAFETY: a successful call wrote `output.cbData` readable bytes at
    // `output.pbData`, both owned by the OS until `LocalFree`.
    let plain = unsafe { std::slice::from_raw_parts(output.pbData, output.cbData as usize) };
    let plain = plain.to_vec();
    unsafe {
        LocalFree(output.pbData as *mut core::ffi::c_void);
    }
    Ok(plain)
}

#[cfg(test)]
mod tests {
    use base64::Engine;

    #[test]
    #[cfg(target_os = "macos")]
    fn decodes_macos_safe_storage() {
        assert_eq!(
            super::decrypt_macos("djEwiSWYXaBIRVFFzU6zHsfmkA==", b"fixture-password").unwrap(),
            "fixture-token"
        );
        assert!(super::decrypt_macos("djEwiSWYXaBIRVFFzU6zHsfmkA==", b"wrong-password").is_err());
    }

    /// Build the exact Windows `safeStorage` envelope Electron writes: `v10`,
    /// a 12-byte nonce, then the AES-256-GCM ciphertext with its tag appended.
    fn windows_envelope(key: &[u8; 32], plaintext: &[u8], nonce: [u8; 12]) -> String {
        use aes_gcm::aead::{Aead, KeyInit};
        use aes_gcm::{Aes256Gcm, Nonce};

        let cipher = Aes256Gcm::new(key.into());
        let sealed = cipher
            .encrypt(Nonce::from_slice(&nonce), plaintext)
            .expect("encrypt");
        let mut data = b"v10".to_vec();
        data.extend_from_slice(&nonce);
        data.extend_from_slice(&sealed);
        base64::engine::general_purpose::STANDARD.encode(data)
    }

    #[test]
    fn decodes_windows_safe_storage() {
        let key = [7u8; 32];
        let encoded = windows_envelope(&key, b"fixture-windows-token", [3u8; 12]);
        assert_eq!(
            super::decrypt_windows(&encoded, &key).unwrap(),
            "fixture-windows-token"
        );
        assert!(super::decrypt_windows(&encoded, &[8u8; 32]).is_err());
    }

    #[test]
    fn windows_envelope_rejects_foreign_and_truncated_bodies() {
        let key = [7u8; 32];
        // A macOS CBC envelope is `v10` + 16-byte IV + ciphertext and must not
        // be silently accepted by the GCM path.
        let macos = base64::engine::general_purpose::STANDARD.encode(b"v10short");
        assert!(super::decrypt_windows(&macos, &key).is_err());
        // Tampering with the tag must fail rather than return a plaintext.
        let mut raw = base64::engine::general_purpose::STANDARD
            .decode(windows_envelope(&key, b"fixture-windows-token", [3u8; 12]))
            .unwrap();
        let last = raw.len() - 1;
        raw[last] ^= 0xff;
        let tampered = base64::engine::general_purpose::STANDARD.encode(raw);
        assert!(super::decrypt_windows(&tampered, &key).is_err());
    }

    #[test]
    fn plain_tokens_are_returned_unchanged() {
        let token = "header.payload.signature".to_string();
        assert_eq!(
            super::decode(token, std::path::Path::new("/nonexistent")).unwrap(),
            "header.payload.signature"
        );
    }
}

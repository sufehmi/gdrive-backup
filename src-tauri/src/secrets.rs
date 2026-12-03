//! Secure storage for the Google OAuth tokens.
//!
//! Order of preference:
//!
//! 1. The **OS keychain** via [`keyring`] (Windows Credential Manager, macOS
//!    Keychain, Linux Secret Service).
//! 2. An **encrypted fallback file** (AES-256-GCM, mode `0600`) when no keychain
//!    is available — for example on a head-less Linux box without a D-Bus session.
//!
//! Tokens are *never* written to disk in plain text and never logged.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use keyring::Entry;

const SERVICE: &str = "gdrive-backup";
const ACCOUNT: &str = "google-oauth";
const SECRET_ACCOUNT: &str = "google-client-secret";

/// How long the keychain probe may take before it is considered unavailable.
const PROBE_TIMEOUT: Duration = Duration::from_secs(3);

/// How long a *failed* probe is remembered before it is retried.
const PROBE_RETRY_AFTER: Duration = Duration::from_secs(60);

#[derive(Debug, thiserror::Error)]
pub enum SecretError {
    #[error("keychain error: {0}")]
    Keyring(#[from] keyring::Error),
    #[error("token is not valid JSON: {0}")]
    Parse(#[from] serde_json::Error),
    #[error("cannot read/write the encrypted token file: {0}")]
    Io(#[from] std::io::Error),
    #[error("cannot encrypt/decrypt the token: {0}")]
    Crypto(String),
}

fn entry(account: &str) -> Result<Entry, SecretError> {
    Ok(Entry::new(SERVICE, account)?)
}

fn fallback_path(account: &str) -> PathBuf {
    gdrive_core::Config::data_dir().join(format!("{account}.enc"))
}

// ---------------------------------------------------------------------------
// Keychain
// ---------------------------------------------------------------------------

/// Result of the last keychain probe, so a hanging D-Bus/Secret Service call
/// is only attempted once per minute instead of blocking every read/write.
static KEYCHAIN_OK: AtomicBool = AtomicBool::new(true);
static KEYCHAIN_NEXT_RETRY: AtomicU64 = AtomicU64::new(0);

fn keychain_available() -> bool {
    if !KEYCHAIN_OK.load(Ordering::Relaxed) {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        if now < KEYCHAIN_NEXT_RETRY.load(Ordering::Relaxed) {
            return false;
        }
    }

    // The probe itself is moved off-thread and given a deadline, so a hanging
    // Secret Service / D-Bus call cannot freeze the UI. A probe that does not
    // answer in time is treated as "no keychain" and the encrypted file
    // fallback is used instead.
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        // Probe with a harmless read: `NoEntry` means the backend works.
        let ok = match entry("__probe__") {
            Ok(e) => matches!(e.get_password(), Ok(_) | Err(keyring::Error::NoEntry)),
            Err(_) => false,
        };
        let _ = tx.send(ok);
    });
    let ok = rx.recv_timeout(PROBE_TIMEOUT).unwrap_or(false);

    if !ok {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        KEYCHAIN_NEXT_RETRY.store(now + PROBE_RETRY_AFTER.as_secs(), Ordering::Relaxed);
    }
    KEYCHAIN_OK.store(ok, Ordering::Relaxed);
    ok
}

/// Run a keychain operation with a deadline.
///
/// The Secret Service backend talks to D-Bus, which can block for a long time
/// when the session bus is unavailable or the service is stuck. Every call is
/// therefore executed on a helper thread and given a timeout; on timeout the
/// encrypted-file fallback is used instead.
fn bounded_keychain_call<T, F>(timeout: Duration, f: F) -> Option<T>
where
    F: FnOnce() -> T + Send + 'static,
    T: Send + 'static,
{
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(f());
    });
    rx.recv_timeout(timeout).ok()
}

/// Store a secret under `account`.
fn store(account: &str, value: &str) -> Result<(), SecretError> {
    if keychain_available() {
        let value_owned = value.to_string();
        let acct = account.to_string();
        let value_for_call = value_owned.clone();
        let result = bounded_keychain_call(PROBE_TIMEOUT, move || -> Result<(), SecretError> {
            entry(&acct)?
                .set_password(&value_for_call)
                .map_err(SecretError::from)
        });
        match result {
            Some(Ok(())) => return Ok(()),
            Some(Err(e)) => {
                log::warn!("keychain write failed ({e}); using encrypted file fallback");
            }
            None => {
                log::warn!("keychain write timed out; using encrypted file fallback");
            }
        }
        return write_fallback(account, &value_owned);
    }
    write_fallback(account, value)
}

fn load(account: &str) -> Result<Option<String>, SecretError> {
    if keychain_available() {
        let acct = account.to_string();
        let result =
            bounded_keychain_call(PROBE_TIMEOUT, move || -> Result<String, SecretError> {
                entry(&acct)?.get_password().map_err(SecretError::from)
            });
        match result {
            Some(Ok(v)) => return Ok(Some(v)),
            Some(Err(SecretError::Keyring(keyring::Error::NoEntry))) => {
                // Perhaps it was stored by the fallback before the keychain
                // became available.
                if let Some(v) = read_fallback(account)? {
                    return Ok(Some(v));
                }
                return Ok(None);
            }
            Some(Err(e)) => {
                log::warn!("keychain read failed ({e}); trying the encrypted fallback");
                return read_fallback(account);
            }
            None => {
                log::warn!("keychain read timed out; trying the encrypted fallback");
                return read_fallback(account);
            }
        }
    }
    read_fallback(account)
}

fn clear(account: &str) -> Result<(), SecretError> {
    if keychain_available() {
        let acct = account.to_string();
        let result = bounded_keychain_call(PROBE_TIMEOUT, move || -> Result<(), SecretError> {
            entry(&acct)?.delete_credential().map_err(SecretError::from)
        });
        match result {
            Some(Ok(())) | Some(Err(SecretError::Keyring(keyring::Error::NoEntry))) => {}
            Some(Err(e)) => return Err(e),
            None => {
                log::warn!("keychain delete timed out; removing the fallback file only");
            }
        }
    }
    let path = fallback_path(account);
    if path.exists() {
        std::fs::remove_file(path)?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Encrypted fallback (AES-256-GCM, key derived from the machine id)
// ---------------------------------------------------------------------------

fn machine_key() -> Result<[u8; 32], SecretError> {
    use sha2::{Digest, Sha256};
    let id = machine_uid::get().map_err(|e| {
        SecretError::Crypto(format!(
            "no machine id available for the encrypted fallback: {e}"
        ))
    })?;
    let mut hasher = Sha256::new();
    hasher.update(b"gdrive-backup/v1/");
    hasher.update(id.as_bytes());
    let digest = hasher.finalize();
    let mut key = [0u8; 32];
    key.copy_from_slice(&digest);
    Ok(key)
}

fn write_fallback(account: &str, value: &str) -> Result<(), SecretError> {
    use aes_gcm::aead::{Aead, KeyInit, OsRng};
    use aes_gcm::{AeadCore, Aes256Gcm, Key};

    let key_bytes = machine_key()?;
    let key = Key::<Aes256Gcm>::from_slice(&key_bytes);
    let cipher = Aes256Gcm::new(key);
    let nonce = Aes256Gcm::generate_nonce(&mut OsRng);
    let ciphertext = cipher
        .encrypt(&nonce, value.as_bytes())
        .map_err(|e| SecretError::Crypto(format!("encrypt: {e}")))?;

    let mut bytes = Vec::with_capacity(nonce.len() + ciphertext.len());
    bytes.extend_from_slice(nonce.as_slice());
    bytes.extend_from_slice(&ciphertext);

    let path = fallback_path(account);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(&path, bytes)?;
    set_private_permissions(&path)?;
    Ok(())
}

fn read_fallback(account: &str) -> Result<Option<String>, SecretError> {
    use aes_gcm::aead::{Aead, KeyInit};
    use aes_gcm::{Aes256Gcm, Key, Nonce};

    let path = fallback_path(account);
    if !path.exists() {
        return Ok(None);
    }
    let bytes = std::fs::read(&path)?;
    if bytes.len() < 12 {
        return Err(SecretError::Crypto("token file is truncated".into()));
    }
    let (nonce_bytes, ciphertext) = bytes.split_at(12);
    let key_bytes = machine_key()?;
    let key = Key::<Aes256Gcm>::from_slice(&key_bytes);
    let cipher = Aes256Gcm::new(key);
    let nonce = Nonce::from_slice(nonce_bytes);
    let plain = cipher
        .decrypt(nonce, ciphertext)
        .map_err(|e| SecretError::Crypto(format!("decrypt: {e}")))?;
    String::from_utf8(plain)
        .map(Some)
        .map_err(|e| SecretError::Crypto(format!("token is not valid UTF-8: {e}")))
}

#[cfg(unix)]
fn set_private_permissions(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
}

#[cfg(not(unix))]
fn set_private_permissions(_path: &Path) -> std::io::Result<()> {
    Ok(())
}

// ---------------------------------------------------------------------------
// Public API
// ---------------------------------------------------------------------------

/// Store the JSON-serialised token set.
pub fn store_tokens(json: &str) -> Result<(), SecretError> {
    store(ACCOUNT, json)
}

/// Load the token set, or `None` when not signed in yet.
pub fn load_tokens() -> Result<Option<String>, SecretError> {
    load(ACCOUNT)
}

/// Remove the stored tokens (Sign out).
pub fn clear_tokens() -> Result<(), SecretError> {
    clear(ACCOUNT)
}

/// Store the OAuth client secret (kept separate from the client id).
pub fn store_client_secret(secret: &str) -> Result<(), SecretError> {
    store(SECRET_ACCOUNT, secret)
}

pub fn load_client_secret() -> Result<Option<String>, SecretError> {
    load(SECRET_ACCOUNT)
}

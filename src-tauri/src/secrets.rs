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

use keyring::Entry;

const SERVICE: &str = "gdrive-backup";
const ACCOUNT: &str = "google-oauth";
const SECRET_ACCOUNT: &str = "google-client-secret";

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

fn keychain_available() -> bool {
    // Probe with a harmless read: `NoEntry` means the backend works.
    match entry("__probe__") {
        Ok(e) => matches!(e.get_password(), Ok(_) | Err(keyring::Error::NoEntry)),
        Err(_) => false,
    }
}

/// Store a secret under `account`.
fn store(account: &str, value: &str) -> Result<(), SecretError> {
    if keychain_available() {
        if let Err(e) = entry(account)?.set_password(value) {
            log::warn!("keychain write failed ({e}); using encrypted file fallback");
            return write_fallback(account, value);
        }
        return Ok(());
    }
    write_fallback(account, value)
}

fn load(account: &str) -> Result<Option<String>, SecretError> {
    if keychain_available() {
        match entry(account)?.get_password() {
            Ok(v) => return Ok(Some(v)),
            Err(keyring::Error::NoEntry) => {
                // Perhaps it was stored by the fallback before the keychain
                // became available.
                if let Some(v) = read_fallback(account)? {
                    return Ok(Some(v));
                }
                return Ok(None);
            }
            Err(e) => {
                log::warn!("keychain read failed ({e}); trying the encrypted fallback");
                return read_fallback(account);
            }
        }
    }
    read_fallback(account)
}

fn clear(account: &str) -> Result<(), SecretError> {
    if keychain_available() {
        match entry(account)?.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => {}
            Err(e) => return Err(e.into()),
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

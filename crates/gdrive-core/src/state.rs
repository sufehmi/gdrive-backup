//! Persistent per-file state used to detect changes between backup runs.
//!
//! The state file is what makes uploads *incremental*: a file whose fingerprint
//! matches the previous run is skipped entirely.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum StateError {
    #[error("io error on {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("state file is not valid JSON: {0}")]
    Parse(#[from] serde_json::Error),
}

/// Information remembered about a single backed-up file.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct StateEntry {
    /// Size in bytes at the time of the last successful upload.
    pub size: u64,
    /// Modification time (unix seconds) at the time of the last successful upload.
    pub mtime_unix: i64,
    pub sha256: String,
    pub md5: String,
    /// Drive file id assigned when this file was uploaded (always app-created).
    pub drive_file_id: Option<String>,
    /// `md5Checksum` reported by Drive after upload — used for verification.
    pub drive_md5: Option<String>,
    pub uploaded_at: Option<DateTime<Utc>>,
}

/// Keyed by the stable relative path of the file within its backup root.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct StateStore {
    #[serde(default)]
    pub entries: BTreeMap<String, StateEntry>,
    #[serde(skip)]
    path: Option<PathBuf>,
}

impl StateStore {
    /// Conventional on-disk location of the state file.
    pub fn default_path() -> PathBuf {
        crate::Config::data_dir().join("state.json")
    }

    pub fn load(path: &Path) -> Result<Self, StateError> {
        match fs::read_to_string(path) {
            Ok(text) => {
                let mut store: StateStore = serde_json::from_str(&text)?;
                store.path = Some(path.to_path_buf());
                Ok(store)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(StateStore {
                entries: BTreeMap::new(),
                path: Some(path.to_path_buf()),
            }),
            Err(source) => Err(StateError::Io {
                path: path.to_path_buf(),
                source,
            }),
        }
    }

    /// Atomic write: the previous state must survive a crash mid-save.
    pub fn save(&self) -> Result<(), StateError> {
        let path = self.path.clone().ok_or_else(|| StateError::Io {
            path: PathBuf::from("<unset>"),
            source: std::io::Error::new(std::io::ErrorKind::InvalidInput, "state path is not set"),
        })?;
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|source| StateError::Io {
                path: parent.to_path_buf(),
                source,
            })?;
        }
        let tmp = path.with_extension("json.tmp");
        let body = serde_json::to_string_pretty(self)?;
        fs::write(&tmp, body).map_err(|source| StateError::Io {
            path: tmp.clone(),
            source,
        })?;
        fs::rename(&tmp, &path).map_err(|source| StateError::Io {
            path: path.clone(),
            source,
        })?;
        Ok(())
    }

    pub fn get(&self, rel_path: &str) -> Option<&StateEntry> {
        self.entries.get(rel_path)
    }

    pub fn upsert(&mut self, rel_path: &str, entry: StateEntry) {
        self.entries.insert(rel_path.to_string(), entry);
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Keys that exist in the state but not in the current scan. These are reported
    /// as "missing locally" and are **never** deleted on Drive.
    pub fn missing_from(&self, current: &[String]) -> Vec<String> {
        self.entries
            .keys()
            .filter(|k| !current.contains(k))
            .cloned()
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(size: u64) -> StateEntry {
        StateEntry {
            size,
            mtime_unix: 1_700_000_000,
            sha256: "a".repeat(64),
            md5: "b".repeat(32),
            drive_file_id: Some("drive-id-1".into()),
            drive_md5: Some("b".repeat(32)),
            uploaded_at: None,
        }
    }

    #[test]
    fn missing_file_is_empty_state() {
        let dir = tempfile::tempdir().unwrap();
        let store = StateStore::load(&dir.path().join("state.json")).unwrap();
        assert!(store.is_empty());
    }

    #[test]
    fn roundtrip_and_upsert() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        let mut store = StateStore::load(&path).unwrap();
        store.upsert("docs/a.txt", entry(10));
        store.upsert("docs/b.txt", entry(20));
        store.save().unwrap();

        let reloaded = StateStore::load(&path).unwrap();
        assert_eq!(reloaded.len(), 2);
        assert_eq!(reloaded.get("docs/a.txt").unwrap().size, 10);
        assert_eq!(
            reloaded.get("docs/b.txt").unwrap().drive_file_id.as_deref(),
            Some("drive-id-1")
        );
    }

    #[test]
    fn missing_locally_is_reported_not_deleted() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = StateStore::load(&dir.path().join("state.json")).unwrap();
        store.upsert("a", entry(1));
        store.upsert("b", entry(2));
        let current = vec!["a".to_string()];
        assert_eq!(store.missing_from(&current), vec!["b".to_string()]);
        // state must be untouched: nothing is ever removed automatically.
        assert_eq!(store.len(), 2);
    }
}

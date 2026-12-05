//! Persistent per-file state used to detect changes between backup runs.
//!
//! The state file is what makes downloads *incremental*: an item whose Drive
//! metadata matches the previous run is skipped entirely.
//!
//! **Keying**: entries are keyed by the Drive **file id**, not by the local path.
//! Drive ids are stable across renames, so a file that is renamed on Drive is
//! recognised as the same file instead of being downloaded twice under two names.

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

/// Information remembered about a single backed-up Drive item.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct StateEntry {
    /// Drive file id (also the key of the map).
    pub drive_file_id: String,
    /// Path of the local copy, relative to the destination folder.
    pub rel_path: String,
    /// Size in bytes as reported by Drive at the time of the last download.
    pub size: u64,
    /// Drive `modifiedTime` at the time of the last download.
    pub modified_time: Option<String>,
    /// `md5Checksum` reported by Drive (absent for Workspace exports).
    pub drive_md5: Option<String>,
    /// SHA-256 of the local file as written by us.
    pub local_sha256: String,
    /// MD5 of the local file as written by us.
    pub local_md5: String,
    /// True when the local copy was produced by `files.export` rather than `alt=media`.
    pub exported: bool,
    /// The mime type the copy was really written in, when it is a Workspace
    /// export. It is not necessarily the one that was asked for: Drive refuses
    /// some documents in the configured format and exports them in a fallback
    /// format instead.
    /// When the configured export format changes (the 1.0.6 move from
    /// Microsoft Office to OpenDocument), this is what makes the difference
    /// between "nothing to do" and "this document must be exported again".
    #[serde(default)]
    pub exported_mime: Option<String>,
    /// The export format that was **configured** when the copy was made.
    ///
    /// It differs from `exported_mime` when Drive refused the configured
    /// format and a fallback format was used instead — the configured format
    /// is remembered so the fallback is not paid for again on every run.
    #[serde(default)]
    pub export_requested_mime: Option<String>,
    pub downloaded_at: Option<DateTime<Utc>>,
}

/// Keyed by the Drive file id.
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

    pub fn get(&self, drive_file_id: &str) -> Option<&StateEntry> {
        self.entries.get(drive_file_id)
    }

    pub fn upsert(&mut self, drive_file_id: &str, entry: StateEntry) {
        self.entries.insert(drive_file_id.to_string(), entry);
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Entries whose Drive id is no longer present in the current listing.
    ///
    /// These are reported as "no longer on Drive" and their **local copy is kept**.
    /// The caller decides when to drop the entry from the state.
    pub fn gone_from_drive(&self, current_ids: &[String]) -> Vec<String> {
        self.entries
            .keys()
            .filter(|id| !current_ids.iter().any(|c| c == *id))
            .cloned()
            .collect()
    }

    /// Drop a single entry (used for items that disappeared from Drive).
    pub fn remove(&mut self, drive_file_id: &str) -> Option<StateEntry> {
        self.entries.remove(drive_file_id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(id: &str, rel: &str, size: u64) -> StateEntry {
        StateEntry {
            drive_file_id: id.into(),
            rel_path: rel.into(),
            size,
            modified_time: Some("2026-01-01T00:00:00.000Z".into()),
            drive_md5: Some("b".repeat(32)),
            local_sha256: "a".repeat(64),
            local_md5: "b".repeat(32),
            exported: false,
            exported_mime: None,
            export_requested_mime: None,
            downloaded_at: None,
        }
    }

    #[test]
    fn missing_file_is_empty_state() {
        let dir = tempfile::tempdir().unwrap();
        let store = StateStore::load(&dir.path().join("state.json")).unwrap();
        assert!(store.is_empty());
    }

    #[test]
    fn roundtrip_and_upsert_by_drive_id() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        let mut store = StateStore::load(&path).unwrap();
        store.upsert("id-1", entry("id-1", "docs/a.txt", 10));
        store.upsert("id-2", entry("id-2", "docs/b.txt", 20));
        store.save().unwrap();

        let reloaded = StateStore::load(&path).unwrap();
        assert_eq!(reloaded.len(), 2);
        assert_eq!(reloaded.get("id-1").unwrap().size, 10);
        assert_eq!(reloaded.get("id-2").unwrap().rel_path, "docs/b.txt");
    }

    #[test]
    fn gone_from_drive_is_reported_not_deleted_locally() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = StateStore::load(&dir.path().join("state.json")).unwrap();
        store.upsert("id-1", entry("id-1", "a", 1));
        store.upsert("id-2", entry("id-2", "b", 2));
        let current = vec!["id-1".to_string()];
        assert_eq!(store.gone_from_drive(&current), vec!["id-2".to_string()]);
        // The state itself is untouched by the query.
        assert_eq!(store.len(), 2);
        // Dropping the entry is an explicit action; the local file is never removed.
        assert!(store.remove("id-2").is_some());
        assert_eq!(store.len(), 1);
    }
}

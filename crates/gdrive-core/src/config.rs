//! Configuration loading, validation and persistence (TOML).
//!
//! The configuration is re-read from disk on every execution, including scheduled
//! head-less runs, so changes made in the UI always take effect on the next run.
//!
//! # Direction
//!
//! The **source** is Google Drive (read-only) and the **destination** is a local
//! folder. See [`BackupConfig`].

use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::DRIVE_SCOPE;

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("io error on {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("config parse error: {0}")]
    Parse(#[from] toml::de::Error),
    #[error("config serialize error: {0}")]
    Serialize(#[from] toml::ser::Error),
    #[error("validation error: {0}")]
    Validation(String),
}

/// Backup cadence chosen by the user.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum Frequency {
    /// Never run automatically; only on explicit user request.
    Manual,
    Hourly,
    #[default]
    Daily,
    Weekly,
}

/// Which part of Google Drive is the backup source.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum SourceMode {
    /// The whole "My Drive" of the signed-in account.
    #[default]
    MyDrive,
    /// A single Drive folder (by id), including all of its sub-folders.
    Folder,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct GoogleConfig {
    pub client_id: String,
    /// Always exactly `[DRIVE_SCOPE]`; anything else is rejected by validation.
    pub scopes: Vec<String>,
}

impl Default for GoogleConfig {
    fn default() -> Self {
        Self {
            client_id: String::new(),
            scopes: vec![DRIVE_SCOPE.to_string()],
        }
    }
}

/// What should happen with a Google Workspace document.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum WorkspaceExport {
    /// Skip Workspace documents entirely (they are recorded in the run history).
    Skip,
    /// Export them to an open standard format (`.odt` / `.ods` / `.odp` / `.png`).
    ///
    /// OpenDocument is the default: Google Workspace documents are exported as
    /// ISO-standard open formats, not Microsoft Office formats.
    #[default]
    Binary,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct BackupConfig {
    // --- source: Google Drive (read-only) ---------------------------------
    /// `"my_drive"` (everything) or `"folder"` (one Drive folder and its sub-folders).
    pub source_mode: SourceMode,
    /// Drive folder id; required when `source_mode = "folder"`.
    pub source_folder_id: String,
    /// Display name of the source folder (UI only).
    pub source_folder_name: String,
    /// Include items shared with the user by other people.
    pub include_shared_with_me: bool,
    /// Follow Drive shortcuts to their target (still read-only).
    pub follow_shortcuts: bool,

    // --- destination: a local folder --------------------------------------
    /// Absolute path of the local folder the backup is written to.
    pub destination_dir: PathBuf,
    /// Exclude patterns, matched against the relative Drive path.
    pub exclude_globs: Vec<String>,
    /// 0 = unlimited; bigger remote files are skipped and reported.
    pub max_file_size_mb: u64,

    // --- Google Workspace documents ---------------------------------------
    /// What to do with Docs / Sheets / Slides / Drawings.
    pub workspace_export: WorkspaceExport,
    /// Target mime type for Google Docs.
    pub export_docs_mime: String,
    /// Target mime type for Google Sheets.
    pub export_sheets_mime: String,
    /// Target mime type for Google Slides.
    pub export_slides_mime: String,
    /// Target mime type for Google Drawings.
    pub export_drawings_mime: String,

    // --- runtime -----------------------------------------------------------
    /// Maximum number of files downloaded in parallel (1..=8).
    pub download_concurrency: usize,
    /// Minimum delay between two download starts, in milliseconds (rate limit).
    pub min_download_interval_ms: u64,
}

impl BackupConfig {
    /// The exclude list actually used for a run.
    pub fn effective_excludes(&self) -> Vec<String> {
        let mut list: Vec<String> = DEFAULT_EXCLUDES.iter().map(|s| (*s).to_string()).collect();
        for glob in &self.exclude_globs {
            if !list.contains(glob) {
                list.push(glob.clone());
            }
        }
        list
    }

    /// Human readable description of the source, for the UI.
    pub fn describe_source(&self) -> String {
        match self.source_mode {
            SourceMode::MyDrive => "All of My Drive".into(),
            SourceMode::Folder => {
                if self.source_folder_name.trim().is_empty() {
                    "One Drive folder".into()
                } else {
                    format!("Drive folder “{}”", self.source_folder_name.trim())
                }
            }
        }
    }
}

/// Excludes applied by default (the user's own excludes are added on top).
pub const DEFAULT_EXCLUDES: [&str; 4] = ["*.tmp", "*.part", "*.crdownload", ".DS_Store"];

impl Default for BackupConfig {
    fn default() -> Self {
        Self {
            source_mode: SourceMode::MyDrive,
            source_folder_id: String::new(),
            source_folder_name: String::new(),
            include_shared_with_me: false,
            follow_shortcuts: false,
            destination_dir: PathBuf::from(crate::DEFAULT_DEST_DIR_NAME),
            exclude_globs: DEFAULT_EXCLUDES.iter().map(|s| (*s).to_string()).collect(),
            max_file_size_mb: 0,
            workspace_export: WorkspaceExport::Binary,
            export_docs_mime: "application/vnd.oasis.opendocument.text".into(),
            export_sheets_mime: "application/vnd.oasis.opendocument.spreadsheet".into(),
            export_slides_mime: "application/vnd.oasis.opendocument.presentation".into(),
            export_drawings_mime: "image/png".into(),
            download_concurrency: 2,
            min_download_interval_ms: 0,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ScheduleConfig {
    pub enabled: bool,
    pub frequency: Frequency,
    /// `HH:MM` in local time; only meaningful for daily/weekly.
    pub at: String,
    /// English weekday name, lowercase; only meaningful for weekly.
    pub weekday: String,
    /// Run a backup as soon as the application starts.
    ///
    /// Disabled by default: starting the app must not silently start a
    /// transfer. The user opts in from Settings.
    pub run_on_start: bool,
    pub only_if_idle: bool,
}

impl Default for ScheduleConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            frequency: Frequency::Daily,
            at: "02:00".into(),
            weekday: "sunday".into(),
            run_on_start: false,
            only_if_idle: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    pub version: String,
    pub check_update_on_start: bool,
    pub log_level: String,
    /// When true, a newer version is installed automatically after a check.
    pub auto_install_updates: bool,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            version: env!("CARGO_PKG_VERSION").to_string(),
            check_update_on_start: true,
            log_level: "info".into(),
            auto_install_updates: false,
        }
    }
}

/// Full application configuration, persisted as TOML.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct Config {
    pub google: GoogleConfig,
    pub backup: BackupConfig,
    pub schedule: ScheduleConfig,
    pub app: AppConfig,
}

impl Config {
    /// Default on-disk location: `$XDG_CONFIG_HOME/gdrive-backup/config.toml`
    /// (or the OS equivalent), falling back to a local `./config.toml`.
    pub fn default_path() -> PathBuf {
        dirs::config_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join("gdrive-backup")
            .join("config.toml")
    }

    /// Directory used for state files, secrets fallback and history.
    pub fn data_dir() -> PathBuf {
        dirs::data_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join("gdrive-backup")
    }

    /// Read configuration from `path`. A missing file yields the defaults; a malformed
    /// file is an error (we never silently ignore a user's settings).
    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        match fs::read_to_string(path) {
            Ok(text) => {
                let mut cfg: Config = toml::from_str(&text)?;
                cfg.migrate_legacy_export_mimes();
                cfg.validate()?;
                Ok(cfg)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Config::default()),
            Err(source) => Err(ConfigError::Io {
                path: path.to_path_buf(),
                source,
            }),
        }
    }

    /// Migrate configurations written by versions that exported Google Workspace
    /// documents as Microsoft Office formats.
    ///
    /// Older releases shipped `export_docs_mime` / `export_sheets_mime` /
    /// `export_slides_mime` defaults pointing at `.docx` / `.xlsx` / `.pptx`.
    /// OpenDocument is the standard default now, so a stored value that is
    /// byte-for-byte one of those old defaults is moved to the matching
    /// OpenDocument type. A value that differs from the old default is a
    /// deliberate user choice (e.g. `application/pdf`) and is left untouched.
    fn migrate_legacy_export_mimes(&mut self) {
        const LEGACY: [(&str, &str); 3] = [
            (
                "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
                "application/vnd.oasis.opendocument.text",
            ),
            (
                "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
                "application/vnd.oasis.opendocument.spreadsheet",
            ),
            (
                "application/vnd.openxmlformats-officedocument.presentationml.presentation",
                "application/vnd.oasis.opendocument.presentation",
            ),
        ];
        for (old, new) in LEGACY {
            if self.backup.export_docs_mime == old {
                self.backup.export_docs_mime = new.into();
            }
            if self.backup.export_sheets_mime == old {
                self.backup.export_sheets_mime = new.into();
            }
            if self.backup.export_slides_mime == old {
                self.backup.export_slides_mime = new.into();
            }
        }
    }

    /// Persist configuration atomically (write temp file, then rename).
    pub fn save(&self, path: &Path) -> Result<(), ConfigError> {
        self.validate()?;
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|source| ConfigError::Io {
                path: parent.to_path_buf(),
                source,
            })?;
        }
        let body = toml::to_string_pretty(self)?;
        let tmp = path.with_extension("toml.tmp");
        fs::write(&tmp, body).map_err(|source| ConfigError::Io {
            path: tmp.clone(),
            source,
        })?;
        fs::rename(&tmp, path).map_err(|source| ConfigError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        Ok(())
    }

    /// Enforce invariants, including the mandatory Drive scope restriction.
    pub fn validate(&self) -> Result<(), ConfigError> {
        for scope in &self.google.scopes {
            if scope != DRIVE_SCOPE {
                return Err(ConfigError::Validation(format!(
                    "scope '{scope}' is not permitted: this application only ever reads Google Drive and must use only '{DRIVE_SCOPE}'"
                )));
            }
        }
        if self.backup.source_mode == SourceMode::Folder
            && self.backup.source_folder_id.trim().is_empty()
        {
            return Err(ConfigError::Validation(
                "backup.source_folder_id must be set when backup.source_mode = 'folder'".into(),
            ));
        }
        if self.backup.destination_dir.as_os_str().is_empty() {
            return Err(ConfigError::Validation(
                "backup.destination_dir must not be empty".into(),
            ));
        }
        if self.schedule.frequency != Frequency::Manual {
            let (h, m) = parse_hhmm(&self.schedule.at)?;
            if h > 23 || m > 59 {
                return Err(ConfigError::Validation(format!(
                    "schedule.at '{}' is not a valid time of day",
                    self.schedule.at
                )));
            }
        }
        if self.schedule.frequency == Frequency::Weekly
            && weekday_index(&self.schedule.weekday).is_none()
        {
            return Err(ConfigError::Validation(format!(
                "schedule.weekday '{}' is not a valid weekday name",
                self.schedule.weekday
            )));
        }
        Ok(())
    }
}

/// Parse `HH:MM`, returning `(hour, minute)`.
pub fn parse_hhmm(s: &str) -> Result<(u32, u32), ConfigError> {
    let (h, m) = s
        .split_once(':')
        .ok_or_else(|| ConfigError::Validation(format!("time '{s}' must use the HH:MM format")))?;
    let hour: u32 = h
        .parse()
        .map_err(|_| ConfigError::Validation(format!("invalid hour in '{s}'")))?;
    let minute: u32 = m
        .parse()
        .map_err(|_| ConfigError::Validation(format!("invalid minute in '{s}'")))?;
    if hour > 23 || minute > 59 {
        return Err(ConfigError::Validation(format!(
            "'{s}' is not a valid time of day"
        )));
    }
    Ok((hour, minute))
}

/// Map an English weekday name to chrono's numbering (0 = Sunday).
pub fn weekday_index(name: &str) -> Option<u32> {
    Some(match name.trim().to_ascii_lowercase().as_str() {
        "sunday" | "sun" => 0,
        "monday" | "mon" => 1,
        "tuesday" | "tue" => 2,
        "wednesday" | "wed" => 3,
        "thursday" | "thu" => 4,
        "friday" | "fri" => 5,
        "saturday" | "sat" => 6,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn valid_config() -> Config {
        let mut cfg = Config::default();
        cfg.backup.destination_dir = PathBuf::from("/tmp/DriveBackup");
        cfg
    }

    #[test]
    fn defaults_use_only_the_drive_readonly_scope() {
        let cfg = Config::default();
        assert_eq!(cfg.google.scopes, vec![DRIVE_SCOPE.to_string()]);
        assert_eq!(
            DRIVE_SCOPE,
            "https://www.googleapis.com/auth/drive.readonly"
        );
    }

    #[test]
    fn rejects_full_drive_scope() {
        let mut cfg = valid_config();
        cfg.google
            .scopes
            .push("https://www.googleapis.com/auth/drive".into());
        let err = cfg.validate().unwrap_err().to_string();
        assert!(err.contains("not permitted"), "unexpected error: {err}");
    }

    #[test]
    fn rejects_drive_file_scope() {
        let mut cfg = valid_config();
        cfg.google.scopes = vec!["https://www.googleapis.com/auth/drive.file".into()];
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn folder_mode_requires_a_folder_id() {
        let mut cfg = valid_config();
        cfg.backup.source_mode = SourceMode::Folder;
        cfg.backup.source_folder_id = String::new();
        assert!(cfg.validate().is_err());
        cfg.backup.source_folder_id = "abc123".into();
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn my_drive_mode_needs_no_folder_id() {
        let cfg = valid_config();
        assert_eq!(cfg.backup.source_mode, SourceMode::MyDrive);
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn rejects_empty_destination() {
        let mut cfg = valid_config();
        cfg.backup.destination_dir = PathBuf::new();
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn workspace_export_defaults_to_opendocument() {
        let cfg = Config::default();
        assert_eq!(
            cfg.backup.export_docs_mime,
            "application/vnd.oasis.opendocument.text"
        );
        assert_eq!(
            cfg.backup.export_sheets_mime,
            "application/vnd.oasis.opendocument.spreadsheet"
        );
        assert_eq!(
            cfg.backup.export_slides_mime,
            "application/vnd.oasis.opendocument.presentation"
        );
        assert_eq!(cfg.backup.export_drawings_mime, "image/png");
    }

    #[test]
    fn a_legacy_microsoft_office_config_is_migrated_to_opendocument() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let legacy = r#"
[google]
client_id = "abc.apps.googleusercontent.com"

[backup]
export_docs_mime = "application/vnd.openxmlformats-officedocument.wordprocessingml.document"
export_sheets_mime = "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet"
export_slides_mime = "application/vnd.openxmlformats-officedocument.presentationml.presentation"
"#;
        std::fs::write(&path, legacy).unwrap();

        let loaded = Config::load(&path).unwrap();
        assert_eq!(
            loaded.backup.export_docs_mime,
            "application/vnd.oasis.opendocument.text"
        );
        assert_eq!(
            loaded.backup.export_sheets_mime,
            "application/vnd.oasis.opendocument.spreadsheet"
        );
        assert_eq!(
            loaded.backup.export_slides_mime,
            "application/vnd.oasis.opendocument.presentation"
        );
    }

    #[test]
    fn a_deliberate_export_format_is_not_migrated() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let custom = r#"
[backup]
export_docs_mime = "application/pdf"
"#;
        std::fs::write(&path, custom).unwrap();

        let loaded = Config::load(&path).unwrap();
        assert_eq!(loaded.backup.export_docs_mime, "application/pdf");
    }

    #[test]
    fn roundtrip_preserves_settings() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested").join("config.toml");
        let mut cfg = valid_config();
        cfg.google.client_id = "abc.apps.googleusercontent.com".into();
        cfg.backup.source_mode = SourceMode::Folder;
        cfg.backup.source_folder_id = "folder-id".into();
        cfg.backup.source_folder_name = "Photos".into();
        cfg.backup.destination_dir = PathBuf::from("/data/DriveBackup");
        cfg.backup.exclude_globs.push("*.iso".into());
        cfg.backup.max_file_size_mb = 512;
        cfg.backup.workspace_export = WorkspaceExport::Skip;
        cfg.schedule.frequency = Frequency::Weekly;
        cfg.schedule.at = "03:30".into();
        cfg.schedule.weekday = "friday".into();
        cfg.save(&path).unwrap();

        let loaded = Config::load(&path).unwrap();
        assert_eq!(loaded.google.client_id, cfg.google.client_id);
        assert_eq!(loaded.backup.source_mode, SourceMode::Folder);
        assert_eq!(loaded.backup.source_folder_id, "folder-id");
        assert_eq!(
            loaded.backup.destination_dir,
            PathBuf::from("/data/DriveBackup")
        );
        assert_eq!(loaded.schedule.frequency, Frequency::Weekly);
        assert_eq!(loaded.schedule.at, "03:30");
        assert_eq!(loaded.schedule.weekday, "friday");
        assert_eq!(loaded.backup.workspace_export, WorkspaceExport::Skip);
        assert!(loaded.backup.exclude_globs.contains(&"*.iso".to_string()));
    }

    #[test]
    fn missing_file_yields_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = Config::load(&dir.path().join("nope.toml")).unwrap();
        assert_eq!(cfg.app.version, env!("CARGO_PKG_VERSION"));
    }

    /// "Run when the app starts" is opt-in.
    ///
    /// A fresh installation must not start a backup just because the
    /// application was opened, so the checkbox is unticked by default.
    #[test]
    fn run_on_start_is_disabled_by_default() {
        let cfg = Config::default();
        assert!(
            !cfg.schedule.run_on_start,
            "run_on_start harus default false (opt-in)"
        );
        // Also via the on-disk path a user actually takes: no config file.
        let dir = tempfile::tempdir().unwrap();
        let cfg = Config::load(&dir.path().join("nope.toml")).unwrap();
        assert!(!cfg.schedule.run_on_start);
    }

    #[test]
    fn rejects_malformed_time_and_weekday() {
        let mut cfg = valid_config();
        cfg.schedule.at = "25:99".into();
        assert!(cfg.validate().is_err());
        cfg.schedule.at = "02:00".into();
        cfg.schedule.frequency = Frequency::Weekly;
        cfg.schedule.weekday = "caturday".into();
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn source_description_is_human_readable() {
        let mut cfg = valid_config();
        assert_eq!(cfg.backup.describe_source(), "All of My Drive");
        cfg.backup.source_mode = SourceMode::Folder;
        cfg.backup.source_folder_name = "Photos".into();
        assert!(cfg.backup.describe_source().contains("Photos"));
    }

    #[test]
    fn parse_hhmm_works() {
        assert_eq!(parse_hhmm("02:30").unwrap(), (2, 30));
        assert!(parse_hhmm("2:30:10").is_err());
        assert!(parse_hhmm("99:00").is_err());
    }
}

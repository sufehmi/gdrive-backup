//! GUI-independent core of **gDrive-Backup**.
//!
//! Everything in this crate is free of Tauri/GTK/webkit dependencies so it can be
//! unit-tested head-less on any machine (CI, servers, CI runners for Windows/macOS).
//!
//! # Direction of the data flow (mandatory, see README)
//!
//! **Google Drive is the source; a local folder is the destination.** Data only ever
//! travels *downwards* (Drive → disk). Nothing is ever uploaded back to Drive.
//!
//! # Google Drive access policy (mandatory, see README)
//!
//! * The only OAuth scope used is `https://www.googleapis.com/auth/drive.readonly`.
//! * The Drive client performs **only** `GET` requests (`files.list`, `files.get`,
//!   `files.get?alt=media`, `files.export`). There is no create/update/delete/copy/
//!   permission method anywhere in this crate.
//! * The only filesystem written to is the local destination folder (plus the app's own
//!   config/state/history files). A file that disappears from Drive is never deleted
//!   locally.

pub mod auth;
pub mod backup;
pub mod browser;
pub mod config;
pub mod diff;
pub mod drive;
pub mod scheduler;
pub mod state;
pub mod updater;

pub use backup::{RunReport, RunRequest};
pub use config::{Config, ConfigError, Frequency};
pub use diff::{DownloadPlan, DownloadTarget, RemoteEntry};
pub use drive::{DownloadOutcome, DriveClient, DriveError};
pub use scheduler::{next_run, NextRun};
pub use state::{StateEntry, StateError, StateStore};
pub use updater::{UpdateStatus, Updater};

/// The one and only OAuth scope this application is allowed to request.
///
/// `drive.readonly` grants read access to the user's whole Drive, which is exactly what
/// a *source* of a backup needs. `drive.file` would be useless here (it only sees files
/// the app itself created) and every other scope grants write access, which is forbidden.
pub const DRIVE_SCOPE: &str = "https://www.googleapis.com/auth/drive.readonly";

/// Google OAuth endpoints (desktop-app client, loopback redirect).
pub mod endpoints {
    pub const AUTH: &str = "https://accounts.google.com/o/oauth2/v2/auth";
    pub const TOKEN: &str = "https://oauth2.googleapis.com/token";
    pub const REVOKE: &str = "https://oauth2.googleapis.com/revoke";
}

/// Drive API endpoints. All of them are used with HTTP `GET` only.
pub mod drive_endpoints {
    pub const FILES: &str = "https://www.googleapis.com/drive/v3/files";
    pub const ABOUT: &str = "https://www.googleapis.com/drive/v3/about";
}

/// Drive mime type of a folder.
pub const FOLDER_MIME: &str = "application/vnd.google-apps.folder";
/// Mime type prefix shared by all Google-native (Workspace) documents.
pub const GOOGLE_APPS_PREFIX: &str = "application/vnd.google-apps.";
/// Drive mime type of a shortcut to another item.
pub const SHORTCUT_MIME: &str = "application/vnd.google-apps.shortcut";

/// Default local destination folder name (used when the user has not picked one yet).
pub const DEFAULT_DEST_DIR_NAME: &str = "DriveBackup";
